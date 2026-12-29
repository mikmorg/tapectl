//! Catalog maintenance over the catalog file: the backup, the import that
//! puts a backup back in its place, and the integrity and foreign-key check
//! with its repair. `cli::db` calls these and prints what they return;
//! nothing here prints, and the consent `db import` asks is the caller's.

use crate::error::IoAt;
use std::fs;
use std::path::Path;

use rusqlite::{params, Connection};
use tracing::{info, warn};

use crate::config::TapectlPaths;
use crate::db::{events, invariants, orphans, search_index};
use crate::error::{Result, TapectlError};
pub use crate::policy::coverage::{MovedBack, ReturnedDeposit, ReturnedToService};

/// The tracing target these events carried in `cli/operations.rs`, kept so a
/// log filter or a reader of the log finds them where it always did: the
/// move is not a change in what the log says (ADR-0012 item 347).
const LOG_TARGET: &str = "tapectl::cli::operations";

/// Where `db backup --include-keys` copies the private-key directory for a
/// backup written to `dest`: `dest` with its extension replaced by `keys`
/// (`/mnt/usb/tapectl.db` → `/mnt/usb/tapectl.keys/`; `backup` →
/// `backup.keys/`). Every backup made so far has this layout, so it is kept
/// as the rule (issue #350) — the help text used to say `<dest>.keys`, which
/// is only right for a backup file with no extension.
pub fn keys_backup_path(dest: &Path) -> std::path::PathBuf {
    dest.with_extension("keys")
}

/// The file `db backup PATH` writes (ADR-0012 item 210, OQ20): `path`
/// itself, or, when `path` is a directory, `tapectl-YYYYmmddTHHMMSSZ.db`
/// inside it (`now`, UTC) — the name the scheduled backup gives its copies.
/// A directory used to be refused with a file name to use instead.
pub fn backup_file(path: &Path, now: chrono::DateTime<chrono::Utc>) -> std::path::PathBuf {
    if path.is_dir() {
        path.join(format!("tapectl-{}.db", now.format("%Y%m%dT%H%M%SZ")))
    } else {
        path.to_path_buf()
    }
}

/// Whether `name` is a dated backup [`backup_file`] names in a directory:
/// `tapectl-YYYYmmddTHHMMSSZ.db`, and nothing else.
fn is_dated_backup_name(name: &str) -> bool {
    let Some(stamp) = name
        .strip_prefix("tapectl-")
        .and_then(|n| n.strip_suffix(".db"))
    else {
        return false;
    };
    let b = stamp.as_bytes();
    b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[9..15].iter().all(u8::is_ascii_digit)
}

/// What [`prune_backups`] removed (or, in a dry run, would), and the removal
/// that failed, if one did: the copies removed before it stay named (r25-delta
/// cli-db-1).
#[derive(Debug)]
pub struct Pruned {
    /// The dated backups removed (or that would be), newest first; a copy
    /// whose `.db` was removed is here even when its `.keys` directory then
    /// could not be.
    pub removed: Vec<std::path::PathBuf>,
    /// The removal that failed, which ended the prune.
    pub failed: Option<TapectlError>,
}

/// `db backup DIR --keep N` (ADR-0012 item 365, Q14, review 15 B9-1): the
/// dated backups in `dir` beyond the newest `keep`, removed (each with its
/// `.keys` directory beside it), newest first; a dry run removes nothing and
/// returns what it would. `written`, the copy this run made, counts first
/// and is never removed, whatever its name sorts as. Only dated names
/// ([`is_dated_backup_name`]) are counted or touched: another file in the
/// directory is not a backup this command made. A removal that fails ends
/// the prune, and what was removed before it is still returned.
pub fn prune_backups(dir: &Path, written: &Path, keep: usize, dry_run: bool) -> Result<Pruned> {
    let mut dated: Vec<std::path::PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(is_dated_backup_name))
        .map(|e| e.path())
        .filter(|p| p.file_name() != written.file_name())
        .collect();
    // The stamp sorts as the time: newest first.
    dated.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    let doomed: Vec<std::path::PathBuf> = dated.into_iter().skip(keep.saturating_sub(1)).collect();
    if dry_run {
        return Ok(Pruned {
            removed: doomed,
            failed: None,
        });
    }
    let mut removed = Vec::with_capacity(doomed.len());
    let could_not = |what: &Path, e: std::io::Error| {
        TapectlError::Other(format!(
            "db backup --keep: could not remove {}: {e}",
            what.display()
        ))
    };
    for file in doomed {
        if let Err(e) = fs::remove_file(&file) {
            return Ok(Pruned {
                removed,
                failed: Some(could_not(&file, e)),
            });
        }
        let keys = keys_backup_path(&file);
        removed.push(file);
        if keys.is_dir() {
            if let Err(e) = fs::remove_dir_all(&keys) {
                return Ok(Pruned {
                    removed,
                    failed: Some(could_not(&keys, e)),
                });
            }
        }
    }
    Ok(Pruned {
        removed,
        failed: None,
    })
}

/// The refusal of a backup over `path`, which exists: a backup is never
/// written over another file, and never renamed aside (OQ20).
fn backup_exists_refusal(path: &Path) -> TapectlError {
    TapectlError::Other(format!(
        "db backup refuses: {} exists: name another file (a backup never overwrites one), \
         or a directory, where it gets a dated name",
        path.display()
    ))
}

/// Refuse, by name, a backup file that cannot be written (issue #350), or
/// that exists (OQ20), before anything is opened. SQLite's own answer to
/// each of the first kind was a bare `unable to open database file`.
///
/// A missing directory is refused rather than created: the backup usually
/// goes to removable or network media, and a mistyped or unmounted path
/// would otherwise quietly grow a directory tree on the local disk and put
/// the backup — with `--include-keys`, the private keys — where nobody will
/// look for it.
fn check_backup_destination(dest: &Path, include_keys: bool) -> Result<()> {
    let dir = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !dir.exists() {
        return Err(TapectlError::Other(format!(
            "db backup refuses: the destination directory {} does not exist — create it, \
             or mount the medium it lives on, and run again (db backup does not create \
             directories)",
            dir.display()
        )));
    }
    if !dir.is_dir() {
        return Err(TapectlError::Other(format!(
            "db backup refuses: {} is not a directory, so {} cannot be written",
            dir.display(),
            dest.display()
        )));
    }
    if include_keys && keys_backup_path(dest) == dest {
        return Err(TapectlError::Other(format!(
            "db backup refuses: {} ends in .keys, which is exactly where --include-keys \
             puts the private-key directory — the database file and the key directory would \
             be the same path; give the backup file another extension, e.g. .db",
            dest.display()
        )));
    }
    // A dangling symlink is there too: `symlink_metadata`, not `exists`.
    if dest.symlink_metadata().is_ok() {
        return Err(backup_exists_refusal(dest));
    }
    let keys = keys_backup_path(dest);
    if include_keys && keys.symlink_metadata().is_ok() {
        return Err(TapectlError::Other(format!(
            "db backup refuses: {} exists, and --include-keys copies the private keys there: \
             name another backup file",
            keys.display()
        )));
    }
    Ok(())
}

/// Create `path` empty with mode 0600, so SQLite opens an inode that was
/// never readable by anyone else (and gives its journal the same mode).
/// `create_new`: a file that appeared after [`check_backup_destination`]
/// is refused too, never written over (OQ20). Any other failure is left to
/// SQLite's own open, which reports an unwritable destination by name.
/// Whether this call created the file.
fn precreate_private_file(path: &Path) -> Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(backup_exists_refusal(path)),
        Err(_) => Ok(false),
    }
}

/// What `db backup` did ([`db_backup`]): a dry run's preview, or the copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backup {
    /// `--dry-run`: nothing copied. `file` is the file a real run would
    /// write ([`backup_file`]); `keys_dir` where it would copy the private
    /// keys, `None` without `--include-keys` or with no key directory.
    Previewed {
        file: std::path::PathBuf,
        keys_dir: Option<std::path::PathBuf>,
    },
    /// The copy, and what it copied.
    Copied(BackupReport),
}

#[cfg(test)]
impl Backup {
    /// The copy's report; `None` for a dry run.
    fn copied(self) -> Option<BackupReport> {
        match self {
            Backup::Copied(report) => Some(report),
            Backup::Previewed { .. } => None,
        }
    }
}

/// What a real `db backup` copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    /// The file written: `PATH`, or the dated file in the directory `PATH`
    /// named ([`backup_file`]).
    pub file: std::path::PathBuf,
    /// Where the private keys went — `None` without `--include-keys`, or
    /// when there was no key directory to copy — so the caller can name it
    /// (issue #350).
    pub keys_dir: Option<std::path::PathBuf>,
    /// The size of the database file written (issue #310): what
    /// grows with the never-pruned journals is the time this copy takes.
    pub db_bytes: u64,
    /// The summed size of the key files copied; 0 when none were.
    pub keys_bytes: u64,
    /// Why the copy fails SQLite's integrity check, or `None` when it
    /// passes (ADR-0012 item 250: a reporting tool learns the check from
    /// `status --json`). A failing copy is kept, never removed.
    pub check_failure: Option<String>,
}

impl BackupReport {
    /// The check's word, as `--json` and the event have it.
    pub fn check(&self) -> &'static str {
        match self.check_failure {
            None => "ok",
            Some(_) => "failed",
        }
    }
}

/// SQLite's integrity check on a backup, opened read only so no sidecar is
/// left beside it. `None` is a pass. The env hook
/// `TAPECTL_TEST_BACKUP_CHECK_FAILS` makes a test copy fail.
fn backup_check_failure(file: &Path) -> Option<String> {
    if crate::test_hook::read("TAPECTL_TEST_BACKUP_CHECK_FAILS").is_some() {
        return Some("integrity check failed (test hook)".to_string());
    }
    let rows = crate::db::with_read_only(file, |conn| {
        let mut stmt = conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    });
    match rows {
        // An index that differs is made again from the copy's own tables.
        Ok(rows) if search_index::integrity(&rows) != search_index::Integrity::Damaged => None,
        Ok(rows) => Some(rows.into_iter().take(3).collect::<Vec<_>>().join("; ")),
        Err(e) => Some(e.to_string()),
    }
}

/// The whole catalog `src` is open on, written into `file` by SQLite's
/// online backup, so rows still only in its `-wal` are in the copy. `file`'s
/// connection is closed on return.
fn copy_catalog_into(src: &Connection, file: &Path) -> Result<()> {
    let mut dst = Connection::open(file)?;
    copy_database_in_one_step(src, &mut dst)
}

/// The oldest a copy from before a schema change may be and still be kept
/// ([`copy_before_schema_change`]): an hour, the bound the retired
/// installer's upgrade had on its backup.
const SCHEMA_COPY_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Where the catalog at `db_file` is copied before it leaves schema `from`:
/// beside it, `tapectl.db.before-schema-<from>`.
pub fn before_schema_path(db_file: &Path, from: i64) -> std::path::PathBuf {
    with_sidecar(db_file, &format!(".before-schema-{from}"))
}

/// Copy the catalog at `db_file`, which `conn` is open on, before its schema
/// goes from `from` to `to` (`docs/design/v2.6-install-plan.md` 7.1, T1.5;
/// `docs/design/v2.6-guarantees.md` G2): the way back to the release before.
/// [`crate::db::open`] calls it, and runs no migration when it fails.
///
/// The copy is [`before_schema_path`]. One already there is kept when it is
/// no older than [`SCHEMA_COPY_MAX_AGE`] and passes the check (SQLite's
/// integrity check, and schema version `from`); any other is taken again. A
/// new copy is written under a name of its own, checked and synced, and only
/// then renamed to the final name, so what stands there is always whole and
/// an older copy is lost to nothing but a good one.
///
/// Returns the line that tells the operator, or `None` when another command
/// brought the catalog forward in the meantime: that one made the copy.
pub(crate) fn copy_before_schema_change(
    conn: &Connection,
    db_file: &Path,
    from: i64,
    to: i64,
) -> Result<Option<String>> {
    let file = before_schema_path(db_file, from);
    let shown = file.display();
    let changes = format!("the catalog's schema goes from {from} to {to}");

    // `symlink_metadata`: only a file of this name's own is a copy to keep.
    let there = file.symlink_metadata().ok();
    let age = there
        .as_ref()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok());
    if let Some(age) = age.filter(|age| *age <= SCHEMA_COPY_MAX_AGE) {
        if schema_copy_fault(&file, from).is_none() {
            return Ok(Some(format!(
                "{changes}: the copy made of it {} ago is kept, {shown} (checked); what was \
                 recorded since then is not in it",
                in_minutes(age)
            )));
        }
    }

    match write_schema_copy(conn, &file, from, to) {
        Ok(true) => Ok(Some(format!(
            "{changes}: it was copied first, to {shown} (checked){}",
            if there.is_some() {
                ", in place of an older or damaged copy"
            } else {
                ""
            }
        ))),
        Ok(false) => Ok(None),
        // A busy catalog is not a copy that failed (exit 75, `db::busy`).
        Err(e) if crate::db::busy::is_busy_error(&e) => Err(e),
        Err(e) => Err(TapectlError::CatalogNotCopied {
            from,
            to,
            why: e.to_string(),
        }),
    }
}

/// `age` in whole minutes, for the operator.
fn in_minutes(age: std::time::Duration) -> String {
    match age.as_secs() / 60 {
        0 => "less than a minute".to_string(),
        1 => "1 minute".to_string(),
        n => format!("{n} minutes"),
    }
}

/// Why `file` is no copy of a catalog of schema `from`, or `None` when it is:
/// SQLite's integrity check, then its schema version.
fn schema_copy_fault(file: &Path, from: i64) -> Option<String> {
    if let Some(why) = backup_check_failure(file) {
        return Some(format!(
            "the copy fails SQLite's integrity check ({why}), so the catalog itself is \
             probably damaged: put an earlier backup back with `tapectl db import`"
        ));
    }
    match crate::db::with_read_only(file, crate::db::schema_version) {
        Ok(v) if v == from => None,
        Ok(v) => Some(format!("the copy is of schema {v}, not {from}")),
        Err(e) => Some(format!("the copy cannot be read: {e}")),
    }
}

/// Write [`copy_before_schema_change`]'s copy to `file`. `false`, with
/// nothing written there, when another command has brought the catalog to
/// `to` already, so no migration is left to run.
fn write_schema_copy(conn: &Connection, file: &Path, from: i64, to: i64) -> Result<bool> {
    let dir = match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut prefix = file.file_name().unwrap_or_default().to_os_string();
    prefix.push(".partial-");
    // Created 0600, under a name no other command (or thread) has; removed
    // when dropped, unless it is renamed. Its file is closed before SQLite
    // opens it: a close later would drop SQLite's own locks on it.
    let partial = tempfile::Builder::new()
        .prefix(&prefix)
        .tempfile_in(dir)
        .map_err(|e| {
            TapectlError::Other(format!(
                "cannot create a file in the catalog's folder {}: {e}",
                dir.display()
            ))
        })?
        .into_temp_path();

    let made = (|| {
        copy_catalog_into(conn, &partial)?;
        if let Some(why) = schema_copy_fault(&partial, from) {
            // The copy is of whatever the catalog was when it was read: two
            // commands can be the first to open it after an upgrade.
            if crate::db::schema_version(conn)? >= to {
                return Ok(false);
            }
            return Err(TapectlError::Other(why));
        }
        fs::File::open(&partial)?.sync_all()?;
        // A `-wal` or `-journal` left beside an older copy (someone opened
        // it) would be replayed into the new one.
        for suffix in ["-wal", "-shm", "-journal"] {
            match fs::remove_file(with_sidecar(file, suffix)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(true)
    })();
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(with_sidecar(&partial, suffix));
    }
    if !made? {
        return Ok(false);
    }
    partial
        .persist(file)
        .map_err(|e| e.error)
        .at("move the copy to", file)?;
    sync_parent_dir(file)?;
    Ok(true)
}

/// DB backup using SQLite backup API.
///
/// `dry_run` (issue #247) is checked before EITHER `Connection::open` call
/// below: `rusqlite`/SQLite creates its target file the instant `open` is
/// called, before a single page is copied, so even opening `dest` would
/// already be the side effect a dry run promises not to have — a half-built
/// or zero-byte backup file is worse than none. The destination checks run
/// first, dry run included, so a preview refuses exactly what a real run
/// would.
///
/// Returns what was copied ([`Backup::Copied`]); a dry run copies nothing
/// and returns what it would do ([`Backup::Previewed`]). The caller prints
/// either.
pub fn db_backup(
    paths: &TapectlPaths,
    dest: &str,
    include_keys: bool,
    dry_run: bool,
) -> Result<Backup> {
    let file = backup_file(Path::new(dest), chrono::Utc::now());
    check_backup_destination(&file, include_keys)?;
    let keys_backup = keys_backup_path(&file);
    let dest = file.display().to_string();

    if dry_run {
        let keys_dir = (include_keys && paths.keys_dir.exists()).then_some(keys_backup);
        return Ok(Backup::Previewed { file, keys_dir });
    }

    let src_conn = rusqlite::Connection::open(&paths.db_file)?;
    // Issue #459 item 4: the backup is the whole catalog — every tenant's
    // unit names and paths — so it is private like the live one (`db::open`
    // makes the live file 0600). The file is created 0600 FROM THE FIRST
    // byte rather than at the process umask and tightened afterwards (and
    // tightened again below). Best effort, as `secure_path` is: the
    // destination may be removable or foreign-owned media that cannot be
    // chmod'ed, and that is no reason to fail a backup. Only a file that is
    // there already refuses (OQ20).
    let created = precreate_private_file(&file)?;
    // The file is this run's own from here: a copy that fails (a busy
    // catalog, a full disk) removes the file this run created, so running
    // the same command again is not refused as "exists" by what the failure
    // left. The connection is closed with the closure, before the file is
    // measured, so the size is the finished file's.
    if let Err(e) = copy_catalog_into(&src_conn, &file) {
        if created {
            let _ = fs::remove_file(&file);
        }
        return Err(e);
    }
    crate::config::secure_path(&file, 0o600);
    let db_bytes = fs::metadata(&file).at("read the size of", &file)?.len();

    // Issue #40: unconditionally copying every private key to an arbitrary
    // operator-chosen destination (USB stick, network share, cloud-synced
    // folder) with no flag and no warning made that destination a silent
    // key-escrow point. `--include-keys` is opt-in (default off — the DB
    // alone is the common case), and the copy path still ONLY existed
    // because ADR-0005's Heir Kit (#69) is deferred and unbuilt: gating +
    // warning is the right call today, not deprecating the only key-export
    // path there is.
    let mut keys_copied_to = None;
    let mut keys_bytes = 0;
    if include_keys {
        if paths.keys_dir.exists() {
            keys_bytes = copy_dir_all(&paths.keys_dir, &keys_backup)?;
            warn!(
                target: LOG_TARGET,
                destination = %keys_backup.display(),
                "private key material copied to backup destination — treat this location as secret"
            );
            keys_copied_to = Some(keys_backup);
        }
    } else {
        info!(target: LOG_TARGET, "--include-keys not set; private keys were not copied to this backup");
    }

    let check_failure = backup_check_failure(&file);
    info!(target: LOG_TARGET, dest = %dest, bytes = db_bytes, "database backup complete");
    Ok(Backup::Copied(BackupReport {
        check_failure,
        file,
        keys_dir: keys_copied_to,
        db_bytes,
        keys_bytes,
    }))
}

/// Write the event of a backup `db backup` made, its age and its check for
/// `status` and `audit` (ADR-0012 item 250), waiting out a busy catalog for
/// `policy`: the copy is done, so this is work to record, not a command to
/// fail fast.
pub fn record_backup(
    conn: &Connection,
    report: &BackupReport,
    include_keys: bool,
    policy: crate::db::busy::BusyPolicy,
) -> Result<()> {
    crate::db::busy::retry(policy, "the backup", || {
        crate::db::events::log_event(
            conn,
            "catalog",
            0,
            None,
            crate::db::events::DB_BACKUP,
            None,
            None,
            Some(&report.file.display().to_string()),
            Some(
                &serde_json::json!({
                    "bytes": report.db_bytes,
                    "check": report.check(),
                    "keys_included": include_keys,
                })
                .to_string(),
            ),
            None,
        )?;
        Ok(())
    })
}

/// What `db import` did ([`db_import`]), for the caller to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Import {
    /// `--dry-run`: nothing changed.
    Previewed {
        /// The live catalog's path.
        destination: String,
        /// The source's schema version.
        source_schema_version: i64,
        /// What the source is: its schema version, and that it passes its
        /// integrity check or is older and will be migrated.
        version_fact: String,
        /// Where the catalog it replaces is kept, or that there is none.
        kept_fact: String,
        /// Where the replaced catalog would be kept; `None` with no catalog.
        kept: Option<String>,
        /// The volumes the import would return to service
        /// ([`returned_to_service`]); `None` when there is no catalog to
        /// compare the source with, or the two could not be compared.
        returned_to_service: Option<Vec<ReturnedToService>>,
        /// What the comparison leaves unknown.
        untold: Untold,
        /// Said when the live catalog has changes still only in its `-wal`
        /// that this dry run could not read ([`previewed_return`]): the list
        /// above may miss what they hold.
        later_changes_unread: Option<String>,
        /// What `db fsck` would find in the source ([`faults_of`]).
        faults: Vec<String>,
    },
    /// The source is the live catalog now.
    Imported {
        /// The source's schema version.
        source_schema_version: i64,
        /// Where the replaced catalog is kept; `None` when there was none.
        kept: Option<String>,
        /// The volumes the import returned to service, as the consent
        /// listed them; `None` when there was no catalog to compare the
        /// source with, or the two could not be compared.
        returned_to_service: Option<Vec<ReturnedToService>>,
        /// What the comparison leaves unknown, as the consent said it.
        untold: Untold,
        /// What `db fsck` finds in it ([`faults_of`]).
        faults: Vec<String>,
        /// Its keys whose files are not under this home's `keys/`, or are
        /// other keys: what a host that was lost shows here first.
        keys: Vec<crate::crypto::keys::KeyFileFinding>,
    },
}

/// What an import brings back beside volumes, and cannot say of the volumes,
/// where the backup and the catalog it replaces were compared: with any of
/// it but `moved`, the import is recorded as not compared, beside what was
/// found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Untold {
    /// The volumes the backup counts as copies and the catalog it replaces
    /// has no row for: in a home made anew for the import, every one.
    pub unrecorded: Vec<String>,
    /// The catalog it replaces is itself an import not settled and not
    /// compared in full, so what came back with that one stays unknown.
    pub doubt_kept: bool,
    /// The warehouse deposits the backup has and the catalog it replaces has
    /// not: removed since, and counted as copies again.
    pub deposits: Vec<ReturnedDeposit>,
    /// The volumes the import puts back at another place. A copy is no less
    /// one for it, so it is said and leaves nothing in doubt.
    pub moved: Vec<MovedBack>,
}

impl Untold {
    /// Nothing the import brings back is in doubt.
    pub fn is_nothing(&self) -> bool {
        self.knows_the_volumes() && self.deposits.is_empty()
    }

    /// Which volumes came back into service is known in full.
    pub fn knows_the_volumes(&self) -> bool {
        self.unrecorded.is_empty() && !self.doubt_kept
    }

    /// What the import's record says of the deposits and the places, each
    /// part behind a comma.
    fn detail(&self) -> String {
        let mut said = String::new();
        if !self.deposits.is_empty() {
            said.push_str(&format!(
                ", and had no {}, which {} here",
                deposits_named(&self.deposits),
                match self.deposits.len() {
                    1 => "counts as a copy",
                    _ => "count as copies",
                }
            ));
        }
        if !self.moved.is_empty() {
            const SHOWN: usize = 3;
            let shown = self
                .moved
                .iter()
                .take(SHOWN)
                .map(|m| format!("\"{}\" {}", m.label, at_place(m.now_at.as_deref())))
                .collect::<Vec<_>>()
                .join(", ");
            let more = match self.moved.len().saturating_sub(SHOWN) {
                0 => String::new(),
                n => format!(" and {n} more elsewhere than here"),
            };
            said.push_str(&format!(", and had volume {shown}{more}"));
        }
        said
    }

    /// `volume "A"`, or `volumes "A", "B", "C" and 4 more`.
    fn named(&self) -> String {
        const SHOWN: usize = 3;
        let shown = self
            .unrecorded
            .iter()
            .take(SHOWN)
            .map(|label| format!("\"{label}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let more = match self.unrecorded.len().saturating_sub(SHOWN) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        let volumes = match self.unrecorded.len() {
            1 => "volume",
            _ => "volumes",
        };
        format!("{volumes} {shown}{more}")
    }
}

/// `deposit of "A" at "b2"`, or each of several, comma apart.
fn deposits_named(deposits: &[ReturnedDeposit]) -> String {
    deposits
        .iter()
        .map(|d| format!("deposit of \"{}\" at \"{}\"", d.label, d.place))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `at "home"`, or that no place is recorded.
fn at_place(place: Option<&str>) -> String {
    match place {
        Some(place) => format!("at \"{place}\""),
        None => "at no recorded place".to_string(),
    }
}

/// DB import: restore a backup file over the live database.
///
/// Always destructive — the live database's entire contents are replaced
/// with `import_path`'s. Always gated on consent (ADR-0008 Tier 2): after
/// the checks and the session locks, before anything is kept or replaced,
/// `consent(action, facts)` is asked, and an `Err` from it is returned as
/// it is, with nothing changed. The caller asks the operator (`cli::db`:
/// `--yes` overrides; a non-interactive session with no `--yes` refuses
/// rather than assuming consent — see `cli::consent`). A dry run
/// (`dry_run`) reports what would happen, changes nothing and asks nothing.
///
/// Issue #530, in this order:
/// 1. **The source is checked** ([`crate::db::check_import_source`]): it is
///    an SQLite database that passes its integrity check, a tapectl
///    catalog, and of a schema version this binary can open. A refusal
///    replaces nothing, and a dry run refuses the same.
/// 2. **The live catalog is never opened as a database.** `main.rs` lets
///    this command past the initialization gate, the config load and
///    `db::open`, so it runs when `tapectl.db` is missing, empty, not a
///    database, or failing its integrity check: the four states a catalog
///    to be replaced is in.
/// 3. **What it replaces is kept**, byte for byte, beside it as
///    `tapectl-replaced-<UTC stamp>.db` ([`kept_catalog_path`]), with its
///    `-wal` (the commits not yet checkpointed into the file) or a hot
///    `-journal` as the kept copy's own. Both are synced, and the directory, before
///    anything is replaced: a process killed between the two leaves the
///    live catalog as it was and the copy whole.
/// 4. **The replacement is a rename.** The source is copied into a new file
///    beside the catalog, synced, and renamed over it, after the old
///    `-wal`/`-shm` are removed: a stale `-wal` beside the new file would
///    be replayed into it.
pub fn db_import(
    paths: &TapectlPaths,
    import_path: &str,
    dry_run: bool,
    consent: &mut dyn FnMut(&str, &[String]) -> Result<()>,
) -> Result<Import> {
    db_import_stepping(paths, import_path, dry_run, consent, &mut || Ok(()))
}

/// The file `db import` keeps the catalog it replaces in: beside it, named
/// `tapectl-replaced-<YYYYmmddTHHMMSSZ>.db` (`now`, UTC), in the dated form
/// `db backup` gives a directory's copies.
pub fn kept_catalog_path(db_file: &Path, now: chrono::DateTime<chrono::Utc>) -> std::path::PathBuf {
    let stem = db_file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tapectl".to_string());
    db_file.with_file_name(format!(
        "{stem}-replaced-{}.db",
        now.format("%Y%m%dT%H%M%SZ")
    ))
}

/// `path` with SQLite's sidecar `suffix` (`-wal`, `-shm`) appended to the
/// whole file name, as SQLite names them.
fn with_sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

/// `fsync` the directory `file` is in, so a rename or a new name in it is
/// on the disk.
fn sync_parent_dir(file: &Path) -> Result<()> {
    let dir = match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Copy `from` to `to`, a name that must not exist yet, created 0600, and
/// sync it to the disk.
fn copy_file_synced(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut src = fs::File::open(from).at("open", from)?;
    let mut dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .map_err(|e| TapectlError::Other(format!("cannot create {}: {e}", to.display())))?;
    std::io::copy(&mut src, &mut dst)?;
    dst.sync_all()?;
    Ok(())
}

/// [`db_import`] with `after_keep` run between the kept copy and the
/// replacement — the point a test stops it at, as a killed process would
/// stop (issue #530). An `Err` from it returns at once, as a death there
/// would: nothing after it runs.
fn db_import_stepping(
    paths: &TapectlPaths,
    import_path: &str,
    dry_run: bool,
    consent: &mut dyn FnMut(&str, &[String]) -> Result<()>,
    after_keep: &mut dyn FnMut() -> Result<()>,
) -> Result<Import> {
    let source = Path::new(import_path);
    if !source.exists() {
        return Err(TapectlError::Other(format!(
            "import source not found: {import_path}"
        )));
    }
    // A split layout's state folder: "is its filesystem mounted?", typed.
    paths.require_state_folder()?;
    if !paths.home.is_dir() {
        return Err(TapectlError::Other(format!(
            "db import refuses: there is no tapectl home at {}. It puts a catalog back into a \
             home that exists, beside its config.toml and keys/: put the home back first \
             (install.md §8), then import",
            paths.home.display()
        )));
    }
    let live = &paths.db_file;
    if let (Ok(a), Ok(b)) = (fs::canonicalize(source), fs::canonicalize(live)) {
        if a == b {
            return Err(TapectlError::Other(format!(
                "db import refuses: {import_path} is the live catalog itself"
            )));
        }
    }
    let checked = crate::db::check_import_source(source)?;
    let (faults, keys) = crate::db::with_read_only(source, |conn| {
        let written = crate::policy::tenancy::written_stage_sets(conn, None)?;
        let sealed_to = |key: &str| crate::policy::tenancy::a_tape_may_be_sealed_to(&written, key);
        Ok((
            faults_of(conn, checked.index_damaged)?,
            crate::crypto::keys::key_file_findings(
                conn,
                &paths.keys_dir,
                &paths.keys_shown(),
                &sealed_to,
            )?,
        ))
    })?;
    let live_exists = live.symlink_metadata().is_ok();
    let now = chrono::Utc::now();
    let kept = kept_catalog_path(live, now);
    if live_exists && kept.symlink_metadata().is_ok() {
        return Err(TapectlError::Other(format!(
            "db import refuses: {} exists, where the catalog it replaces would be kept; \
             run it again in a second",
            kept.display()
        )));
    }

    let dest_display = live.display().to_string();
    let kept_display = kept.display().to_string();
    let version_fact = if checked.schema_version < checked.latest {
        format!(
            "{import_path} is a catalog of schema version {}, older than this tapectl's {}: \
             the next command migrates it",
            checked.schema_version, checked.latest
        )
    } else {
        format!(
            "{import_path} is a catalog of schema version {}, this tapectl's own, and passes \
             SQLite's integrity check",
            checked.schema_version
        )
    };
    let kept_fact = if live_exists {
        format!("the catalog it replaces is kept, as it is, at {kept_display}")
    } else {
        format!("there is no catalog at {dest_display} to replace")
    };

    if dry_run {
        let (compared, later_changes_unread) = previewed_return(live, source, live_exists);
        let (returned_to_service, untold) = told(compared);
        return Ok(Import::Previewed {
            destination: dest_display,
            source_schema_version: checked.schema_version,
            version_fact,
            kept_fact,
            kept: live_exists.then_some(kept_display),
            returned_to_service,
            untold,
            later_changes_unread,
            faults,
        });
    }

    // A-3 (#613; ADR-0012 items 316 and 326): a session running against the
    // catalog would go on committing to the file this replaces, and what it
    // records would be in neither the new catalog nor the kept copy. So the
    // locks every session holds are taken here, without waiting, before
    // anything is asked or kept, and held until the new catalog is in place:
    // a probe alone would let a session start between it and the rename.
    let _session_locks = take_the_session_locks(live)?;

    // Review 16 CP-2: what the live catalog knows that the backup does not,
    // where it makes a copy count again. Read under the session locks, so
    // nothing is recording into the live catalog while it is read.
    let compared = returned_to_service(live, source, live_exists, LiveRead::UnderTheLocks);

    let replaced_newest_record = compared.as_ref().and_then(|c| c.newest_record.clone());
    let (returned_to_service, untold) = told(compared);
    let returned = returned_to_service.as_deref();

    let action = format!("import \"{import_path}\" over the live database");
    let mut facts = vec![
        format!(
            "this OVERWRITES the entire live database at {dest_display} with the contents of {import_path}"
        ),
        version_fact,
        kept_fact,
    ];
    facts.extend(db_import_returned_facts(import_path, returned));
    facts.extend(db_import_untold_facts(import_path, &untold));
    facts.extend(db_import_fault_facts(import_path, &faults));

    consent(&action, &facts)?;

    // Keep what is replaced, synced, before anything is replaced.
    let live_wal = with_sidecar(live, "-wal");
    if live_exists {
        copy_file_synced(live, &kept)?;
        for suffix in ["-wal", "-journal"] {
            let sidecar = with_sidecar(live, suffix);
            if sidecar.exists() {
                copy_file_synced(&sidecar, &with_sidecar(&kept, suffix))?;
            }
        }
        sync_parent_dir(&kept)?;
    }
    after_keep()?;

    // The new catalog, whole and synced, beside the old one.
    let incoming = with_sidecar(live, &format!(".import-{}", std::process::id()));
    for path in [incoming.clone(), with_sidecar(&incoming, "-journal")] {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    precreate_private_file(&incoming)?;
    let built = crate::db::with_read_only(source, |src_conn| {
        let mut dst_conn = rusqlite::Connection::open(&incoming)?;
        copy_database_in_one_step(src_conn, &mut dst_conn)?;
        drop(dst_conn);
        // What was imported, and what it put back in service: in the
        // catalog before it is the live one, so no catalog is ever an
        // import that does not say so.
        let record = crate::db::marks::ImportRecord {
            compared: returned.is_some() && untold.is_nothing(),
            detail: if live_exists {
                let mut detail = format!("the catalog it replaced is kept at {kept_display}");
                if returned.is_none() {
                    detail.push_str(", and the two could not be compared");
                }
                if !untold.unrecorded.is_empty() {
                    detail.push_str(&format!(", and held no record of {}", untold.named()));
                }
                if untold.doubt_kept {
                    detail.push_str(", and was itself put back by an import that was not settled");
                }
                detail.push_str(&untold.detail());
                detail
            } else {
                "there was no catalog here to replace".to_string()
            },
            newest_record: newest_record(src_conn)?,
            replaced_newest_record,
            returned: returned
                .unwrap_or_default()
                .iter()
                .map(|v| crate::db::marks::ReturnedVolume {
                    volume_id: v.volume_id,
                    label: v.label.clone(),
                    was: v.now.clone(),
                })
                .collect(),
        };
        record_the_import(&incoming, source, now, &record)?;
        fs::File::open(&incoming)?.sync_all()?;
        Ok(())
    });
    if let Err(e) = built {
        for path in [incoming.clone(), with_sidecar(&incoming, "-journal")] {
            let _ = fs::remove_file(path);
        }
        return Err(e);
    }

    // A `-wal`, `-shm` or hot `-journal` of the old catalog beside the new
    // file would be replayed (or rolled back) into it: they go first (the
    // `-wal` is in the kept copy).
    for sidecar in [
        live_wal,
        with_sidecar(live, "-shm"),
        with_sidecar(live, "-journal"),
    ] {
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    fs::rename(&incoming, live).at("move the imported catalog to", live)?;
    sync_parent_dir(live)?;
    crate::config::secure_path(live, 0o600);

    Ok(Import::Imported {
        source_schema_version: checked.schema_version,
        kept: live_exists.then_some(kept_display),
        returned_to_service,
        untold,
        faults,
        keys,
    })
}

/// What `db fsck` finds in a catalog that passes SQLite's integrity check,
/// asked of a backup before it is imported: rows whose parent is gone, a
/// search index that is damaged (`index_damaged`, which its integrity check
/// said) or has not the paths' count, and the contradictions of
/// [`crate::db::invariants`]. Reads only, and takes no lock, so FTS5's own
/// comparison is `db fsck`'s to make, after the import.
fn faults_of(conn: &Connection, index_damaged: bool) -> Result<Vec<String>> {
    let mut faults = foreign_key_check_issues(conn)?;
    let counts = search_index::counts(conn)?;
    if index_damaged || counts.paths != counts.indexed {
        faults.push(search_index::finding(counts));
    }
    faults.extend(invariants::findings(conn)?.findings);
    Ok(faults)
}

/// The consent facts for a backup's faults ([`faults_of`]): none is a reason
/// to refuse it, which may be the only one there is.
pub fn db_import_fault_facts(import_path: &str, faults: &[String]) -> Vec<String> {
    faults
        .iter()
        .map(|fault| format!("{import_path} has a fault `tapectl db fsck` names: {fault}"))
        .collect()
}

/// The closing lines for the same faults, once the backup is the catalog.
pub fn db_import_fault_lines(faults: &[String]) -> Vec<String> {
    if faults.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "the catalog imported has {} of its own, which came with the backup. `tapectl db \
         fsck` names {} and says what can be done:",
        crate::render::plural(faults.len() as i64, "fault", "faults"),
        if faults.len() == 1 { "it" } else { "them" }
    )];
    lines.extend(faults.iter().map(|fault| format!("  {fault}")));
    lines
}

/// The closing lines for the keys whose files did not come back with the
/// catalog, as `tapectl audit` says them from now on.
pub fn db_import_key_lines(
    paths: &TapectlPaths,
    keys: &[crate::crypto::keys::KeyFileFinding],
) -> Vec<String> {
    if keys.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "its keys and the files under {}/ do not agree; `tapectl audit` says so until they do:",
        paths.keys_shown()
    )];
    for k in keys {
        lines.push(format!("  {}: {}", k.message, k.action));
    }
    lines
}

/// Write into `incoming`, the copy of `source` that is about to be the live
/// catalog, that it was imported ([`crate::db::marks::record_import`]), and
/// that `source` is a backup of it: it holds all this catalog holds at this
/// moment, so the backup-age check counts from now. One transaction, in a
/// rollback journal, so that no `-wal` is left beside a file about to be
/// renamed.
fn record_the_import(
    incoming: &Path,
    source: &Path,
    now: chrono::DateTime<chrono::Utc>,
    record: &crate::db::marks::ImportRecord,
) -> Result<()> {
    let file = fs::canonicalize(source)
        .unwrap_or_else(|_| source.to_path_buf())
        .display()
        .to_string();
    let bytes = fs::metadata(source).at("read the size of", source)?.len();
    let conn = Connection::open(incoming)?;
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    let tx = crate::db::busy::immediate_tx(&conn)?;
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    crate::db::marks::record_import(&tx, &stamp, &file, record)?;
    crate::db::events::log_event(
        &tx,
        "catalog",
        0,
        None,
        crate::db::events::DB_BACKUP,
        None,
        None,
        Some(&file),
        Some(
            &serde_json::json!({
                "bytes": bytes, "check": "ok", "keys_included": false, "from": "db_import",
            })
            .to_string(),
        ),
        None,
    )?;
    tx.commit()?;
    Ok(())
}

/// The time of the newest event `conn`'s catalog has.
fn newest_record(conn: &Connection) -> Result<Option<String>> {
    Ok(conn.query_row("SELECT MAX(timestamp) FROM events", [], |r| r.get(0))?)
}

/// The backup and the live catalog, compared.
struct Compared {
    /// The volumes the import brings back into service.
    returned: Vec<ReturnedToService>,
    untold: Untold,
    /// The live catalog's newest event.
    newest_record: Option<String>,
}

/// What was compared as the caller is told it: the list, `None` where nothing
/// was compared, and what stays unknown beside it.
fn told(compared: Option<Compared>) -> (Option<Vec<ReturnedToService>>, Untold) {
    match compared {
        Some(c) => (Some(c.returned), c.untold),
        None => (None, Untold::default()),
    }
}

/// How [`returned_to_service`] opens the live catalog.
#[derive(Clone, Copy)]
enum LiveRead {
    /// A dry run, which holds no lock: `immutable=1`, the main file alone,
    /// nothing made beside it ([`open_immutable`]).
    Immutable,
    /// A dry run beside a `-wal` and a `-shm` that are both already there:
    /// an ordinary read-only open, which reads the `-wal` through them and
    /// makes and removes nothing ([`previewed_return`]).
    BesideItsSidecars,
    /// The real run, holding every session lock: an ordinary read-only
    /// open, which reads the `-wal` too.
    UnderTheLocks,
}

/// The volumes this import returns to service (review 16 CP-2, Q-IMP (a)):
/// the backup at `source` holds each sealed and ok, and the live catalog has
/// since retired, erased or quarantined it
/// ([`crate::policy::coverage::returned_to_service_by`]).
///
/// `None` when nothing was compared, and so nothing can be listed: there is
/// no live catalog (one that was lost, the state `db import` is for, as much
/// as a home that never held one: nothing here can tell them apart), or the
/// live catalog will not read, or the backup is of a schema too old to hold
/// the columns. An empty list is a comparison that found no such volume; what
/// it could not judge is beside it ([`Untold`]).
fn returned_to_service(
    live: &Path,
    source: &Path,
    live_exists: bool,
    read: LiveRead,
) -> Option<Compared> {
    if !live_exists {
        return None;
    }
    match compare_with_the_live_catalog(live, source, read) {
        Ok(compared) => Some(compared),
        Err(e) => {
            warn!("db import: the live catalog and the backup could not be compared: {e}");
            None
        }
    }
}

fn compare_with_the_live_catalog(live: &Path, source: &Path, read: LiveRead) -> Result<Compared> {
    let compare = |live_conn: &Connection| {
        crate::db::with_read_only(source, |older| {
            let held = crate::policy::coverage::returned_to_service_by(live_conn, older)?;
            Ok(Compared {
                returned: held.returned,
                untold: Untold {
                    unrecorded: held.unrecorded,
                    doubt_kept: crate::db::marks::import_doubt(live_conn)?.not_compared,
                    deposits: held.deposits,
                    moved: held.moved,
                },
                newest_record: newest_record(live_conn)?,
            })
        })
    };
    match read {
        LiveRead::Immutable => open_immutable(live)
            .map_err(TapectlError::from)
            .and_then(|conn| compare(&conn)),
        LiveRead::BesideItsSidecars => {
            use rusqlite::OpenFlags;
            Connection::open_with_flags(
                live,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(TapectlError::from)
            .and_then(|conn| compare(&conn))
        }
        LiveRead::UnderTheLocks => crate::db::with_read_only(live, compare),
    }
}

/// A dry run's [`returned_to_service`], and what it could not read.
///
/// A dry run holds no lock, so it makes and removes nothing beside the live
/// catalog: a session may be using what is there. The main file alone is
/// read as an immutable file. When the catalog has changes still only in its
/// `-wal` (the file is there and not empty), they are read too if the
/// `-shm` is also there, by an ordinary read-only open, which then makes
/// neither file and removes none. It is not a read that writes nothing: a
/// reader of a catalog in WAL mode takes its locks in the `-shm` and may set
/// its read mark there, as the session using the catalog expects of any
/// other reader. Where that cannot be done (no `-shm`, or
/// the open fails), the main file is read alone and the second value says
/// that later changes may be missing; the real run reads them under the
/// locks.
fn previewed_return(
    live: &Path,
    source: &Path,
    live_exists: bool,
) -> (Option<Compared>, Option<String>) {
    let wal = with_sidecar(live, "-wal");
    let later_changes = live_exists && fs::metadata(&wal).is_ok_and(|m| m.len() > 0);
    if !later_changes {
        return (
            returned_to_service(live, source, live_exists, LiveRead::Immutable),
            None,
        );
    }
    if with_sidecar(live, "-shm").symlink_metadata().is_ok() {
        if let Ok(compared) =
            compare_with_the_live_catalog(live, source, LiveRead::BesideItsSidecars)
        {
            return (Some(compared), None);
        }
    }
    (
        returned_to_service(live, source, live_exists, LiveRead::Immutable),
        Some(format!(
            "the live catalog may have changes that are not yet in its main file ({} is not \
             empty), and this dry run read the main file alone: a volume recorded, retired, \
             erased or quarantined in such a change is missing here. The import itself reads \
             them",
            wal.display()
        )),
    )
}

/// The consent facts for [`returned_to_service`]'s answer: one for each
/// volume, or one that says the list could not be made.
pub fn db_import_returned_facts(
    import_path: &str,
    returned: Option<&[ReturnedToService]>,
) -> Vec<String> {
    match returned {
        // One line for each way of not comparing: no catalog here (lost, or
        // a home that never held one), one that does not read, or a backup
        // that does not.
        None => vec![format!(
            "no catalog here could be compared with {import_path} (there is none, the one \
             here does not read, or the backup does not): a volume retired, erased or \
             quarantined since that backup \
             was made counts as a copy again after the import, and tapectl cannot list them. \
             A home that never held a catalog has none"
        )],
        Some(list) => list
            .iter()
            .map(|v| match v.carried {
                false => format!(
                    "volume \"{}\" is {} in the live catalog and sealed in {import_path}: the \
                     import returns it to service, and it counts as a copy again",
                    v.label, v.now
                ),
                true => format!(
                    "volume \"{}\" was {} in a catalog an earlier import replaced, and that \
                     import is not settled: it is sealed in {import_path} too, and goes on \
                     counting as a copy",
                    v.label, v.now
                ),
            })
            .collect(),
    }
}

/// The consent facts for what the comparison leaves unknown ([`Untold`]).
pub fn db_import_untold_facts(import_path: &str, untold: &Untold) -> Vec<String> {
    let mut facts = Vec::new();
    if !untold.unrecorded.is_empty() {
        let (it, was, counts) = match untold.unrecorded.len() {
            1 => ("it", "was", "it counts as a copy"),
            _ => ("they", "were", "each counts as a copy"),
        };
        facts.push(format!(
            "the catalog it replaces holds no record of {}, sealed in {import_path}, so it \
             cannot say whether {it} {was} given up since that backup was made: {counts} after \
             the import",
            untold.named()
        ));
    }
    if untold.doubt_kept {
        facts.push(
            "the catalog here was itself put back by an import that is not settled and could \
             not say of every volume or deposit whether it had been given up: what that one \
             brought back into service stays unknown after this one"
                .to_string(),
        );
    }
    facts.extend(untold.deposits.iter().map(|d| {
        format!(
            "the catalog it replaces has no deposit of volume \"{}\" at \"{}\", which {import_path} \
             has: {}, and it counts as a copy again after the import",
            d.label,
            d.place,
            how_a_deposit_went(d, "that backup")
        )
    }));
    facts.extend(untold.moved.iter().map(|m| {
        format!(
            "volume \"{}\" is {} in the catalog it replaces and {} in {import_path}: the import \
             puts the older place back",
            m.label,
            at_place(m.now_at.as_deref()),
            at_place(m.back_at.as_deref())
        )
    }));
    facts
}

/// How a deposit the replaced catalog has not came to be missing from it.
fn how_a_deposit_went(d: &ReturnedDeposit, backup: &str) -> String {
    match d.place_unknown {
        false => format!("it was removed since {backup} was made"),
        true => format!("it was removed since {backup} was made, or its place renamed"),
    }
}

/// The live catalog at `live` opened as an IMMUTABLE file (`immutable=1`):
/// no lock taken, and no `-wal` or `-shm` made beside it. The main file
/// alone is read.
fn open_immutable(live: &Path) -> rusqlite::Result<Connection> {
    use rusqlite::OpenFlags;
    let path = live.to_string_lossy();
    let escaped = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    Connection::open_with_flags(
        format!("file:{escaped}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

/// Take every session lock of the catalog at `live` for `db import`
/// ([`crate::staging::lock::take_every_session_lock`]): the volumes are the
/// ones the live catalog names ([`volumes_the_live_catalog_names`]), and
/// none when it will not read (it may be missing or damaged, the states it
/// is replaced in; the lockfiles already there are taken either way). One
/// held refuses, naming it and its holder, before anything is asked, kept or
/// replaced.
fn take_the_session_locks(live: &Path) -> Result<crate::staging::lock::SessionLocks> {
    let volumes = volumes_the_live_catalog_names(live);
    match crate::staging::lock::take_every_session_lock(live, &volumes)? {
        Ok(locks) => Ok(locks),
        Err(held) => Err(TapectlError::Other(format!(
            "db import refused: {} ({}) is held{}. A tapectl command is running against this \
             catalog right now, and it would go on recording into the catalog this import \
             replaces: what it records would be in neither the new catalog nor the kept copy. \
             Nothing was changed. Run `db import` again once that command has finished; if it \
             was killed, the kernel has already let its lock go.",
            held.what,
            held.path.display(),
            held.holders
        ))),
    }
}

/// The `(id, label)` of every volume the live catalog at `live` names, read
/// as an IMMUTABLE file (`immutable=1`): no lock taken, and no `-wal` or
/// `-shm` made beside it, which a read-only open makes and then removes
/// ([`crate::db::with_read_only`]), and which a session opening the catalog
/// in that moment would be using. The main file alone is read: a volume
/// still only in a live `-wal` is missed, and is found by its lockfile. Any
/// failure (no file, not a database, a page torn by a writer) reads as none.
fn volumes_the_live_catalog_names(live: &Path) -> Vec<(i64, String)> {
    if !live.is_file() {
        return Vec::new();
    }
    let read = || -> rusqlite::Result<Vec<(i64, String)>> {
        let conn = open_immutable(live)?;
        let mut stmt = conn.prepare("SELECT id, label FROM volumes ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    };
    read().unwrap_or_default()
}

/// Whether the catalog at `path` (the kept copy of one `db import` replaced)
/// answers the query the closing line names for it: its volumes, each with
/// its status and condition. Read as an immutable file, nothing made beside
/// it.
fn reads_its_volumes(path: &Path) -> bool {
    open_immutable(path).is_ok_and(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM (SELECT label, status, observed_condition FROM volumes)",
            [],
            |r| r.get::<_, i64>(0),
        )
        .is_ok()
    })
}

/// What `db import` says when it has put `import_path` in the catalog's
/// place, `kept` naming where the catalog it replaced is kept, (ADR-0012
/// item 316) how a tape written after the backup comes back, and (review 16
/// CP-1 and CP-2) what an older backup undoes: each volume it returned to
/// service again, by name, with the command that says so again, and the
/// order to work in.
pub fn db_import_closing_lines(
    import_path: &str,
    kept: Option<&str>,
    returned: Option<&[ReturnedToService]>,
    untold: &Untold,
) -> Vec<String> {
    let mut lines = vec![format!("database imported from {import_path}")];
    if let Some(kept) = kept {
        lines.push(format!("the catalog it replaced is kept at {kept}"));
    }
    // ADR-0012 item 316: a tape written after the backup was made is this
    // catalog's own, and the catalog now does not hold it.
    lines.push(
        "a tape written after this backup was made is not in it: for each, `tapectl catalog \
         rebuild --from-volume --device <DEVICE> --key <KEY>` puts its volume back from the tape"
            .to_string(),
    );
    // Review 16 CP-1 and CP-2: the order, before anything is listed.
    lines.push(
        "this catalog is as old as the backup: a volume retired, erased or quarantined since \
         then counts as a copy again, and a version made now can take a number a later tape \
         already holds. Rebuild from every tape written or changed since the backup BEFORE any \
         `snapshot create`, `stage create`, `unit remove`, `volume retire` or `cartridge erase`"
            .to_string(),
    );
    // What is said again from the operator's own record when nothing lists
    // it: the tapes say what they hold, never what was given up.
    const FROM_YOUR_RECORD: &str = "The rebuilds above put back what the tapes written since \
         hold; what was retired, erased or quarantined since, and each warehouse deposit \
         removed, has to be said again from your own record (`tapectl volume retire <LABEL>`, \
         `tapectl volume deposit remove <LABEL> --from <PLACE>`)";
    match returned {
        None => lines.push(match kept {
            // Nothing was replaced: a lost catalog and a new home alike.
            None => format!(
                "there was no catalog here to compare this one with. If one was lost, each \
                 volume it had retired, erased or quarantined since the backup was made \
                 counts as a copy again, and tapectl cannot list them (a home that never held \
                 a catalog has none). {FROM_YOUR_RECORD}"
            ),
            // The replaced catalog knows; this one, which `tapectl volume
            // list` reads now, holds every one of them sealed.
            Some(kept) if reads_its_volumes(Path::new(kept)) => format!(
                "the catalog it replaced could not be compared with this one, so the volumes \
                 it had retired, erased or quarantined, which count as copies again, are not \
                 listed. It is kept at {kept} and reads: `sqlite3 -readonly '{kept}' \"SELECT \
                 label, status, observed_condition FROM volumes\"` shows what it said of \
                 each, to say again here"
            ),
            Some(kept) => format!(
                "the catalog it replaced could not be compared with this one, and its copy \
                 kept at {kept} does not read either: the volumes retired, erased or \
                 quarantined since the backup was made, which count as copies again, cannot \
                 be listed. {FROM_YOUR_RECORD}"
            ),
        }),
        Some(list) => {
            for v in list {
                let cartridge = v.cartridge.as_deref().unwrap_or("<CARTRIDGE>");
                let mut again = match v.now.as_str() {
                    "quarantined" => format!(
                        "it is trusted again until a verify proves it bad: `tapectl volume \
                         verify {} --device <DEVICE>`",
                        v.label
                    ),
                    // `mark-erased` records erased whatever volume the
                    // catalog has on the cartridge: this one, until a newer
                    // tape on the same cartridge is rebuilt.
                    "erased" => format!(
                        "its tape was erased. Only if its cartridge was not written again, \
                         say so again: `tapectl cartridge mark-erased {cartridge}`, which \
                         names the volume it records erased and asks. If the cartridge was \
                         written again, do not: rebuilding from the tape it holds now \
                         records this volume erased, and `mark-erased` after that would \
                         record the newer one erased"
                    ),
                    _ if v.cartridge_unretired => String::new(),
                    _ => format!(
                        "if its tape is still given up, say so again: `tapectl volume retire {}`",
                        v.label
                    ),
                };
                // ADR-0011: a medium declared unfit, usable again. `cartridge
                // retire` retires the volume on it too; it comes after
                // `mark-erased`, which a retired cartridge refuses.
                if v.cartridge_unretired {
                    if !again.is_empty() {
                        again.push_str(". And ");
                    }
                    again.push_str(&format!(
                        "its cartridge {cartridge} was retired for good in that catalog and \
                         is usable again in this one: `tapectl cartridge retire {cartridge}` \
                         says so again{}",
                        match v.now.as_str() {
                            "erased" => ", after the `mark-erased`",
                            _ => ", and retires the volume with it",
                        }
                    ));
                }
                lines.push(format!(
                    "volume \"{}\" was {} in the catalog {} replaced, and is sealed \
                     and counts as a copy again; {again}",
                    v.label,
                    v.now,
                    if v.carried {
                        "an earlier import"
                    } else {
                        "this import"
                    }
                ));
            }
        }
    }
    if !untold.unrecorded.is_empty() {
        let (it, was, counts) = match untold.unrecorded.len() {
            1 => ("it", "was", "it counts as a copy here"),
            _ => ("they", "were", "each counts as a copy here"),
        };
        lines.push(format!(
            "the catalog it replaced held no record of {}, so it could not say whether {it} \
             {was} given up since the backup was made: {counts}, whatever became of its tape. \
             {FROM_YOUR_RECORD}",
            untold.named()
        ));
    }
    if untold.doubt_kept {
        lines.push(
            "the catalog it replaced was itself put back by an import that was not settled and \
             could not say of every volume or deposit whether it had been given up: what that \
             one brought back into service is still not known"
                .to_string(),
        );
    }
    lines.extend(untold.deposits.iter().map(|d| {
        format!(
            "the catalog it replaced had no deposit of volume \"{}\" at \"{}\": {}, and it \
             counts as a copy again here. If it is gone, say so again: `tapectl volume deposit \
             remove {} --from {}`",
            d.label,
            d.place,
            how_a_deposit_went(d, "the backup"),
            crate::unit::shell_word(&d.label),
            crate::unit::shell_word(&d.place)
        )
    }));
    lines.extend(untold.moved.iter().map(|m| {
        let again = match (&m.now_at, m.now_at_known_there) {
            (None, _) => String::new(),
            (Some(place), known) => format!(
                ". If it is still where that catalog had it: `tapectl volume move {} --to {}`{}",
                crate::unit::shell_word(&m.label),
                crate::unit::shell_word(place),
                match known {
                    true => "",
                    false =>
                        ", after `tapectl location add` for that place, which this catalog \
                              does not have",
                }
            ),
        };
        format!(
            "volume \"{}\" was {} in the catalog it replaced, and is {} here{again}",
            m.label,
            at_place(m.now_at.as_deref()),
            at_place(m.back_at.as_deref())
        )
    }));
    // Last, since it comes last: after the rebuilds, and after each volume
    // above was read or given up again.
    let until = match (returned, untold.is_nothing()) {
        (Some([]), true) => "`tapectl audit` says so on every run",
        (Some([_, ..]), true) => {
            "`tapectl audit` says so on every run, and no command gives up a copy whose only \
             others are on the volumes above"
        }
        (Some([_, ..]), false) => {
            "`tapectl audit` says so on every run, a command that gives a copy up says so \
             before it asks, and none gives up a copy whose only others are on volumes the \
             replaced catalog had out of service"
        }
        (None, _) | (Some([]), false) => {
            "`tapectl audit` says so on every run, and a command that gives a copy up says so \
             before it asks"
        }
    };
    lines.push(format!(
        "this import is not settled: until it is, {until}. When you have looked at each of \
         these, say so: `tapectl db settle-import`"
    ));
    lines
}

/// SQLite's online backup of `src` into `dst` in ONE step (issue #377).
/// `step(-1)` copies every page under a single read transaction on `src`,
/// which in WAL mode never blocks a writer and cannot be restarted by one.
/// The 100-pages-per-step loop it replaces restarted the copy on every
/// commit another process made (about 220 steps today, 2,560 at 1 GB), so a
/// backup during a busy session could chase the catalog indefinitely.
/// rusqlite's `run_to_completion` refuses a non-positive page count, hence
/// the loop here; it retries only a busy or locked step.
fn copy_database_in_one_step(
    src: &rusqlite::Connection,
    dst: &mut rusqlite::Connection,
) -> Result<()> {
    use rusqlite::backup::{Backup, StepResult};
    let backup = Backup::new(src, dst)?;
    loop {
        match backup.step(-1).map_err(TapectlError::Database)? {
            StepResult::Done => return Ok(()),
            _ => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

/// DB fsck: integrity check with optional repair.
///
/// Issue #104 fixed three defects here, all worth not reintroducing:
///
/// 1. `PRAGMA integrity_check` returns **many** rows on a damaged database
///    — one per problem, up to SQLite's built-in cap of 100. The old code
///    read it with `query_row`, so a corrupt catalog reported exactly one
///    issue no matter how bad it was, and `fsck` looked *more* reassuring
///    the worse things got. Every row is collected now. The clean case is
///    not "empty" and not "contains ok": a healthy database returns
///    exactly one row whose text is `ok`, so that is the predicate.
/// 2. `--repair`'s DELETEs ran unwrapped, so a failure between them left
///    the catalog half-repaired. Both now share one transaction.
/// 3. A repair deletes records of what is on tape and logged nothing. It
///    now writes an `events` row — **inside** the transaction, so an event
///    can never outlive a rolled-back repair.
/// 4. Issue #177: reporting covered 2 of 35 declared FK edges via two
///    hand-rolled `writes`/`stage_slices` scans, and `--repair`'s DELETEs
///    ran under immediate FK enforcement, so any orphan with children of
///    its own (a `writes` row with `write_positions`, a `stage_slices` row
///    with `write_positions`/`verification_results`)
///    tripped the very constraint it was trying to close and rolled the
///    whole repair back. Reporting now runs `pragma_foreign_key_check`,
///    which is schema-derived and covers every edge without hand-keeping
///    a table list. Repair sets `PRAGMA defer_foreign_keys = ON` for the
///    transaction and loops (check → delete each distinct offending row →
///    check again) until the graph is closed, then commits — deferred
///    checks mean deletion order inside the loop does not matter, only
///    that nothing dangling is left by COMMIT. A **static leaf-first
///    table list was considered and rejected**: it is the same defect
///    (two scans vs. 35 edges) waiting for the next migration to add a
///    36th edge nobody remembers to add to the list.
///
/// `repaired` counts deleted **rows**, not categories (it is rendered as
/// "repaired=N", where a category count is close to meaningless).
///
/// The file search index is compared with the paths it indexes
/// ([`crate::db::search_index`]), which SQLite's integrity check does not do;
/// `--repair` makes it again, and since that loses nothing it is not counted in
/// `repaired`. Then the contradictions no schema rule stops
/// ([`crate::db::invariants`]): findings only, which `--repair` leaves alone.
///
/// This one only reads; [`db_fsck_repair`] is `--repair`.
pub fn db_fsck(conn: &Connection) -> Result<FsckReport> {
    Ok(examine(conn)?.0)
}

/// [`db_fsck`]'s report, and the search index's counts when it differs.
fn examine(conn: &Connection) -> Result<(FsckReport, Option<search_index::Counts>)> {
    let mut report = FsckReport::default();

    // Run integrity check — collect every row, not just the first.
    let integrity: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    // What it says of the file search index is no damage to the catalog's own
    // tables: that is one finding of its own, below.
    let integrity_said = search_index::integrity(&integrity);
    report.integrity_ok = integrity_said != search_index::Integrity::Damaged;
    if !report.integrity_ok {
        for line in &integrity {
            report.issues.push(format!("integrity_check: {line}"));
        }
    }

    // Foreign-key check — schema-derived, covers every declared edge (issue
    // #177). Run regardless of the integrity_check outcome above.
    report.issues.extend(foreign_key_check_issues(conn)?);

    // A catalog SQLite calls damaged is not asked more: a damaged page can
    // answer anything.
    let mut index_differs = None;
    if report.integrity_ok {
        index_differs = if integrity_said == search_index::Integrity::Ok {
            match search_index::check(conn)? {
                search_index::Answer::Agrees => None,
                search_index::Answer::Differs(counts) => Some(counts),
                search_index::Answer::CountsAgreeOnly => {
                    report
                        .notes
                        .push("search index: not checked in full, the catalog is busy".into());
                    None
                }
            }
        } else {
            Some(search_index::counts(conn)?)
        };
        if let Some(counts) = index_differs {
            report.issues.push(search_index::finding(counts));
        }
        let read = invariants::findings(conn)?;
        report.notes.extend(read.notes);
        if !read.findings.is_empty() {
            report.issues.extend(read.findings);
            report.notes.push(invariants::WAY_ON.into());
        }
    } else {
        report.notes.push(
            "the file search index and the catalog's own rules were not checked: the catalog \
             fails SQLite's integrity check"
                .into(),
        );
    }

    Ok((report, index_differs))
}

/// `db fsck --repair`: [`db_fsck`]'s report, and what can be mended.
///
/// The search index is made again with no question, since that loses
/// nothing. Then the rows whose parent row is gone are deleted, and what
/// hangs from them goes with them: each is a record of something, so the
/// operator is shown them first in the catalog's words and asked (`consent`,
/// ADR-0008 Tier 2, as [`db_import`] asks). What is shown is what the repair
/// did in a transaction that was then taken back; after a yes it runs again,
/// and is kept only when it deleted the same. A catalog with neither is not
/// written to and asks nothing.
///
/// `dry_run` (issue #247) stops at the list: `report.dry_run` and
/// `report.described` say what a repair would delete.
pub fn db_fsck_repair(
    conn: &Connection,
    dry_run: bool,
    consent: &mut dyn FnMut(&str, &[String]) -> Result<()>,
) -> Result<FsckReport> {
    let (mut report, index_differs) = examine(conn)?;

    // Issue #530 (ADR-0012 item 249): a repair deletes every row
    // `pragma_foreign_key_check` names, and on a catalog SQLite itself calls
    // damaged that check can name rows whose parent is there (a damaged
    // index), so the repair would delete records of tapes that are fine.
    // Refused, dry run included, with every finding in the refusal; nothing
    // is deleted. The way back is a backup, which `db import` takes over a
    // damaged catalog.
    if !report.integrity_ok {
        let refusal = TapectlError::Other(format!(
            "db fsck --repair refuses: the catalog fails SQLite's integrity check, and a \
             repair that deletes rows by what a damaged catalog reports could delete the \
             records of tapes that are fine. Nothing was deleted. Put a backup back instead \
             (`tapectl db import <backup>`, which keeps this catalog beside it), then run \
             `tapectl db fsck` again. Findings: {}",
            report.issues.join("; ")
        ));
        return Err(refused(&report, refusal));
    }

    let shown = match orphans::violations(conn)?.is_empty() {
        true => Orphans::default(),
        false => shown_and_taken_back(conn, index_differs.is_some())
            .map_err(|e| repair_failed(&e, &report.issues))?,
    };
    report.described = shown.lines();
    if dry_run {
        report.dry_run = true;
        return Ok(report);
    }

    if let Some(counts) = index_differs {
        rebuild_search_index(conn, counts).map_err(|e| repair_failed(&e, &report.issues))?;
        report
            .notes
            .push("the file search index was rebuilt from the catalog's paths".into());
    }
    if shown.named.is_empty() {
        return Ok(report);
    }

    // The index is made again already, whatever the answer.
    let so_far = match index_differs {
        Some(_) => {
            "The file search index was rebuilt before this was asked, which loses nothing; no \
             row was deleted."
        }
        None => "Nothing was changed.",
    };
    let mut facts = report.described.clone();
    facts.push(
        "a backup of this catalog as it is keeps them: `tapectl db backup FILE`, before you say \
         yes"
        .into(),
    );
    consent(
        &format!(
            "delete {} from the catalog",
            crate::render::plural(shown.total(), "row", "rows")
        ),
        &facts,
    )
    .map_err(|e| refused(&report, TapectlError::Other(format!("{e}\n{so_far}"))))?;

    let failed = |e: TapectlError| repair_failed(&e, &report.issues);
    let before = orphans::volumes_kept(conn).map_err(failed)?;
    // IMMEDIATE (`db::busy` rule 2; finding T6): the repair reads
    // `pragma_foreign_key_check` and then deletes. A DEFERRED transaction
    // would fail its first DELETE at once, without `busy_timeout`'s wait,
    // when another process committed after that read.
    let tx = crate::db::busy::immediate_tx(conn).map_err(failed)?;
    let done = delete_orphans(&tx).map_err(failed)?;
    if !done.same_rows_as(&shown) {
        drop(tx);
        return Err(refused(
            &report,
            TapectlError::Other(format!(
                "db fsck --repair refused: the catalog changed while you read: run it again. \
                 {so_far}"
            )),
        ));
    }
    done.log(&tx).map_err(failed)?;
    tx.commit().map_err(|e| failed(e.into()))?;
    let after = orphans::volumes_kept(conn)?;
    report
        .notes
        .extend(orphans::way_back(&before, &after, &done.losing));
    report.repaired = done.named.len();
    report.deleted = done.named;
    Ok(report)
}

/// `refusal`, with the findings for `--json`: the keys of `db fsck`'s own
/// document, and `refused`.
fn refused(report: &FsckReport, refusal: TapectlError) -> TapectlError {
    TapectlError::with_json(
        serde_json::json!({
            "integrity_ok": report.integrity_ok,
            "issues": report.issues,
            "repaired": 0,
            "refused": true,
        }),
        refusal,
    )
}

/// The error of a repair that could not be made. The pre-repair findings go
/// with it, so a failed repair never surfaces a bare "FOREIGN KEY constraint
/// failed" with no context (issue #177 Defect 3). That path should be
/// unreachable for foreign-key reasons; it stays as the belt.
fn repair_failed(e: &TapectlError, issues: &[String]) -> TapectlError {
    let issues_text = if issues.is_empty() {
        "(none)".to_string()
    } else {
        issues.join("; ")
    };
    let text = format!("db fsck --repair failed: {e}. pre-repair issues: {issues_text}");
    // Finding T6, `db::busy` rule 4: a busy catalog is not a verdict, and
    // `main` exits 75 ("run it again") for it only when it stays a busy
    // error. The repair rolled back.
    if crate::db::busy::is_busy_error(e) {
        TapectlError::CatalogBusy(text)
    } else {
        TapectlError::Other(text)
    }
}

/// Make the file search index again, with its `db_fsck_repair` event.
fn rebuild_search_index(conn: &Connection, counts: search_index::Counts) -> Result<()> {
    let tx = crate::db::busy::immediate_tx(conn)?;
    search_index::rebuild(&tx)?;
    events::log_event(
        &tx,
        "system",
        0,
        None,
        "db_fsck_repair",
        None,
        None,
        None,
        Some(&format!(
            "rebuilt the file search index ({}, {} were indexed)",
            crate::render::plural(counts.paths, "path", "paths"),
            counts.indexed
        )),
        None,
    )?;
    tx.commit()?;
    Ok(())
}

/// Read `pragma_foreign_key_check` and render one `issues` line per
/// (child table, parent table, constraint index) group — issue #177.
/// Grouping by constraint index (not just child+parent) keeps two
/// different columns on the same child that both reference the same
/// parent table (e.g. `volume_movements.from_location` and
/// `.to_location`, both -> `locations`) as separate findings, while a
/// single row with several dangling columns still contributes to
/// several groups without inflating the reported row COUNT within any
/// one group beyond that row's single appearance in it.
fn foreign_key_check_issues(conn: &Connection) -> Result<Vec<String>> {
    // `rowid` is NULL for a WITHOUT ROWID table (`file_versions`, migration
    // 030): such a row is counted, and named by its table's key columns
    // instead of a rowid it does not have.
    let mut groups: std::collections::BTreeMap<(String, String, i64), (Vec<i64>, usize)> =
        std::collections::BTreeMap::new();
    for v in orphans::violations(conn)? {
        let group = groups.entry((v.table, v.parent, v.fkid)).or_default();
        match v.rowid {
            Some(id) => group.0.push(id),
            None => group.1 += 1,
        }
    }

    let mut issues = Vec::with_capacity(groups.len());
    for ((table, parent, fkid), (mut rowids, keyless)) in groups {
        rowids.sort_unstable();
        rowids.dedup();
        let count = rowids.len() + keyless;
        let (noun, verb) = if count == 1 {
            ("row", "references")
        } else {
            ("rows", "reference")
        };
        let named = if keyless > 0 {
            format!("by {}", fk_columns(conn, &table, fkid)?.join(", "))
        } else {
            let shown: Vec<String> = rowids.iter().take(5).map(i64::to_string).collect();
            let more = if rowids.len() > shown.len() {
                ", ..."
            } else {
                ""
            };
            format!("rowids {}{more}", shown.join(", "))
        };
        issues.push(format!(
            "foreign_key_check: {count} {noun} in {table} {verb} missing {parent} ({named})"
        ));
    }
    Ok(issues)
}

/// The child columns of foreign key `fkid` on `table`, in key order, and the
/// parent columns they point at (`None` where the key names the parent's
/// primary key implicitly).
fn fk_column_pairs(
    conn: &Connection,
    table: &str,
    fkid: i64,
) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT \"from\", \"to\" FROM pragma_foreign_key_list(?1) WHERE id = ?2 ORDER BY seq",
    )?;
    let pairs = stmt
        .query_map(params![table, fkid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(pairs)
}

fn fk_columns(conn: &Connection, table: &str, fkid: i64) -> Result<Vec<String>> {
    Ok(fk_column_pairs(conn, table, fkid)?
        .into_iter()
        .map(|(from, _)| from)
        .collect())
}

/// Delete the rows of WITHOUT ROWID `table` whose foreign key `fkid` names a
/// missing `parent` row: `pragma_foreign_key_check` gives such a row no
/// rowid to delete by, so the key itself selects them. Returns each deleted
/// row named by its primary key (issue #530), `(col1, col2)=(v1, v2)`.
fn delete_keyless_orphans(
    conn: &Connection,
    table: &str,
    parent: &str,
    fkid: i64,
) -> Result<Vec<String>> {
    let pairs = fk_column_pairs(conn, table, fkid)?;
    let matches = pairs
        .iter()
        .map(|(from, to)| format!("p.\"{}\" = c.\"{from}\"", to.as_deref().unwrap_or("rowid")))
        .collect::<Vec<_>>()
        .join(" AND ");
    let not_null = pairs
        .iter()
        .map(|(from, _)| format!("c.\"{from}\" IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let key: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")?
        .query_map([table], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let returning = key
        .iter()
        .map(|c| format!("quote(\"{c}\")"))
        .collect::<Vec<_>>()
        .join(" || ', ' || ");
    let mut stmt = conn.prepare(&format!(
        "DELETE FROM \"{table}\" AS c WHERE {not_null}
           AND NOT EXISTS (SELECT 1 FROM \"{parent}\" p WHERE {matches})
         RETURNING {returning}"
    ))?;
    let values: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(values
        .into_iter()
        .map(|v| format!("({})=({v})", key.join(", ")))
        .collect())
}

/// What [`delete_orphans`] deleted.
#[derive(Debug, Default)]
struct Orphans {
    /// Each row deleted because its parent was gone: `<table> rowid <n>`, or
    /// `<table> (<key>)=(<values>)` for a WITHOUT ROWID table.
    named: Vec<String>,
    /// The rows of the first pass, those whose parent was gone before
    /// anything was deleted, in words ([`orphans::describe`]).
    described: Vec<String>,
    /// The rows deleted beyond those, by table: named in a later pass, or
    /// deleted by a cascade.
    beyond: std::collections::BTreeMap<String, i64>,
    /// How many the first pass deleted.
    first_pass: i64,
    /// How many rows a foreign key's own action removed or changed.
    cascaded: i64,
    /// The volumes that lost a record of what their tape holds.
    losing: std::collections::BTreeSet<i64>,
}

impl Orphans {
    /// For the operator, before and after.
    fn lines(&self) -> Vec<String> {
        let mut lines = self.described.clone();
        lines.extend(orphans::hanging(&self.beyond));
        lines
    }

    /// Every row deleted.
    fn total(&self) -> i64 {
        self.first_pass + self.beyond.values().sum::<i64>()
    }

    fn same_rows_as(&self, other: &Orphans) -> bool {
        let sorted = |o: &Orphans| {
            let mut named = o.named.clone();
            named.sort_unstable();
            named
        };
        sorted(self) == sorted(other) && self.beyond == other.beyond
    }

    /// Issue #530: the `db_fsck_repair` event names every row deleted, not
    /// per-table counts, so what a repair removed can be identified
    /// afterwards (and found in a backup taken before it).
    fn log(&self, tx: &Connection) -> Result<()> {
        let cascade_note = if self.cascaded > 0 {
            format!("; cascades removed or changed {} more rows", self.cascaded)
        } else {
            String::new()
        };
        events::log_event(
            tx,
            "system",
            0,
            None,
            "db_fsck_repair",
            None,
            None,
            None,
            Some(&format!(
                "deleted {}: {}{cascade_note}",
                self.named.len(),
                self.named.join("; ")
            )),
            None,
        )?;
        Ok(())
    }
}

/// What a repair would delete: [`delete_orphans`] in a transaction that is
/// taken back. With the search index wrong it is made again first, inside
/// the same transaction: deleting a path from an index that never had it is
/// an error of FTS5's.
fn shown_and_taken_back(conn: &Connection, index_differs: bool) -> Result<Orphans> {
    let tx = crate::db::busy::immediate_tx(conn)?;
    if index_differs {
        search_index::rebuild(&tx)?;
    }
    let shown = delete_orphans(&tx)?;
    tx.rollback()?;
    Ok(shown)
}

/// Delete every row `pragma_foreign_key_check` names, children first in
/// effect (not by a hand-kept order — see `db_fsck`'s issue #177 note),
/// inside the caller's transaction, with `PRAGMA defer_foreign_keys = ON` so
/// deleting a row that is still referenced does not itself trip
/// immediate FK enforcement mid-transaction. Loops: check -> delete each
/// distinct (table, rowid) it named -> check again -> until empty. A row
/// named for three dangling columns is one row, deleted once.
fn delete_orphans(tx: &Connection) -> Result<Orphans> {
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
    let before = orphans::tally(tx)?;
    let mut done = Orphans::default();
    let mut first_pass: std::collections::BTreeMap<String, i64> = Default::default();
    // `total_changes()` counts the rows a delete's foreign key actions
    // removed (ON DELETE CASCADE) or changed (SET NULL) too; the delta over
    // what the named deletes did is what the event adds (item 357, Q83).
    let changes_before: i64 = tx.query_row("SELECT total_changes()", [], |r| r.get(0))?;
    for pass in 0.. {
        let violations = orphans::violations(tx)?;
        if violations.is_empty() {
            break;
        }
        if pass == 0 {
            done.described = orphans::describe(tx, &violations)?;
        }
        // Before any of this pass goes: a position is of a volume through
        // its write, which may go first.
        for v in &violations {
            if let Some(rowid) = v.rowid {
                done.losing
                    .extend(orphans::volume_losing(tx, &v.table, rowid)?);
            }
        }
        let mut keyless_done = std::collections::BTreeSet::new();
        for v in violations {
            let mut gone = Vec::new();
            match v.rowid {
                Some(rowid) => {
                    let n = tx.execute(
                        &format!("DELETE FROM \"{}\" WHERE rowid = ?1", v.table),
                        params![rowid],
                    )?;
                    if n > 0 {
                        gone.push(format!("{} rowid {rowid}", v.table));
                    }
                }
                // A WITHOUT ROWID table's violations come back with a NULL
                // rowid and are deleted by their foreign key instead
                // (migration 030).
                None if keyless_done.insert((v.table.clone(), v.fkid)) => {
                    for key in delete_keyless_orphans(tx, &v.table, &v.parent, v.fkid)? {
                        gone.push(format!("{} {key}", v.table));
                    }
                }
                None => {}
            }
            if pass == 0 {
                *first_pass.entry(v.table).or_default() += gone.len() as i64;
            }
            done.named.extend(gone);
        }
    }
    let changes_after: i64 = tx.query_row("SELECT total_changes()", [], |r| r.get(0))?;
    done.cascaded = (changes_after - changes_before - done.named.len() as i64).max(0);
    let after = orphans::tally(tx)?;
    for (table, was) in before {
        let left = after.get(&table).copied().unwrap_or(0);
        let named = first_pass.get(&table).copied().unwrap_or(0);
        if was - left > named {
            done.beyond.insert(table, was - left - named);
        }
    }
    done.first_pass = first_pass.values().sum();
    Ok(done)
}

#[derive(Debug, Default)]
pub struct FsckReport {
    pub integrity_ok: bool,
    pub issues: Vec<String>,
    /// Number of rows deleted by `--repair` (0 when `--repair` was not
    /// passed, and always 0 when `dry_run` is true — see below).
    pub repaired: usize,
    /// Each row `--repair` deleted, named (`<table> rowid <n>`, or the key
    /// of a WITHOUT ROWID table's row), as the `db_fsck_repair` event
    /// records them (issue #530). Empty without `--repair`.
    pub deleted: Vec<String>,
    /// What `--repair` deleted, or with `dry_run` would delete, in words:
    /// what the operator was asked about.
    pub described: Vec<String>,
    /// Issue #247: `--repair --dry-run` stopped at the list (`issues` and
    /// `described`, above) and deleted nothing — `repaired` stays 0 the way it does for a plain `fsck` with no
    /// `--repair` at all, so this is the one field that tells `cli::db::run`
    /// which of those two zero-repair cases it is looking at.
    pub dry_run: bool,
    /// What the operator is told beside the findings: a check not made in
    /// full, or what a repair did that deleted nothing. Not findings: they
    /// change no exit code, and `--json` puts them on stderr.
    pub notes: Vec<String>,
}

/// Recursively copy `src` into `dst`, creating `dst` and every directory
/// under it 0700 as it goes (issue #41 addendum on #40: `db backup`'s
/// `<dest>.keys/` directory used to be created with no mode of its own,
/// even though the `.key` files inside stay 0600 via `fs::copy` preserving
/// source permissions). `secure_path` is best-effort — an operator-chosen
/// backup destination can be a non-Unix filesystem (FAT/exFAT USB stick),
/// and a chmod failing there must not sink an otherwise-good backup.
///
/// Returns the summed size of the files copied (issue #310).
fn copy_dir_all(src: &Path, dst: &Path) -> Result<u64> {
    fs::create_dir_all(dst).at("make the folder", dst)?;
    crate::config::secure_path(dst, 0o700);
    let mut bytes = 0;
    for entry in fs::read_dir(src).at("read the folder", src)? {
        let entry = entry?;
        let dest = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            bytes += copy_dir_all(&entry.path(), &dest)?;
        } else {
            bytes += fs::copy(entry.path(), &dest).at("copy a file to", &dest)?;
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// `db import`'s consent as `cli::db` asks it under `--yes`: given.
    fn yes(action: &str, facts: &[String]) -> Result<()> {
        crate::cli::consent::confirm(action, facts, true)
    }

    /// `db import`'s consent as `cli::db` asks it with no `--yes` (and, in
    /// a test, no terminal): refused.
    fn not_given(action: &str, facts: &[String]) -> Result<()> {
        crate::cli::consent::confirm(action, facts, false)
    }

    /// The backup's record waits out a busy catalog for its policy and then
    /// says it was busy, which the command reports as a warning, the copy
    /// standing; with the catalog free it is one event.
    #[test]
    fn a_backups_record_waits_for_a_busy_catalog() {
        use std::time::Duration;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("tapectl.db");
        let conn = crate::db::open(&path).unwrap();
        conn.pragma_update(None, "busy_timeout", 20).unwrap();
        let report = BackupReport {
            file: tmp.path().join("b.db"),
            keys_dir: None,
            db_bytes: 7,
            keys_bytes: 0,
            check_failure: None,
        };
        let quick = crate::db::busy::BusyPolicy {
            budget: Duration::from_millis(200),
            first_pause: Duration::from_millis(10),
            max_pause: Duration::from_millis(20),
        };
        let other = crate::db::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let err = record_backup(&conn, &report, false, quick).expect_err("held");
        assert!(crate::db::busy::is_busy_error(&err), "{err:?}");
        assert!(crate::db::events::last_backup(&conn).unwrap().is_none());
        let freed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            other.execute_batch("ROLLBACK").unwrap();
        });
        let long = crate::db::busy::BusyPolicy {
            budget: Duration::from_secs(60),
            ..quick
        };
        record_backup(&conn, &report, false, long).unwrap();
        freed.join().unwrap();
        let (_, file, check, _) = crate::db::events::last_backup(&conn).unwrap().unwrap();
        assert!(file.ends_with("b.db") && check == "ok", "{file} {check}");
    }

    /// Issue #38/H12: `db_import`'s always-on ADR-0008 Tier-2 consent
    /// gate. Only the `assume_yes: true` path is exercised at this level
    /// (safe -- short-circuits before stdin); the refusal path itself is
    /// proven, with dependency-injected stdin, in `cli::consent`'s tests.
    mod db_import_consent {
        use super::*;

        /// A fresh tapectl home (real files, not `:memory:` -- `db_import`
        /// opens the destination and source by path) with one tenant row
        /// named `marker_name`, so a test can tell before/after content
        /// apart with a single SELECT.
        fn temp_home_with_marker_tenant(
            marker_name: &str,
        ) -> (tempfile::TempDir, crate::config::TapectlPaths) {
            let tmp = TempDir::new().unwrap();
            let paths = crate::config::TapectlPaths::new(tmp.path().to_path_buf());
            paths.ensure_dirs().unwrap();
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![marker_name],
            )
            .unwrap();
            drop(conn);
            (tmp, paths)
        }

        fn marker_tenant_name(paths: &crate::config::TapectlPaths) -> String {
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.query_row("SELECT name FROM tenants LIMIT 1", [], |r| r.get(0))
                .unwrap()
        }

        #[test]
        fn dry_run_does_not_touch_the_destination_database() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let (_src_tmp, src_paths) = temp_home_with_marker_tenant("source-marker");

            db_import(
                &dest_paths,
                src_paths.db_file.to_str().unwrap(),
                true,
                &mut not_given,
            )
            .expect("dry-run must succeed");

            assert_eq!(
                marker_tenant_name(&dest_paths),
                "dest-original",
                "dry-run must not touch the destination database"
            );
        }

        #[test]
        fn assume_yes_overwrites_the_destination_with_the_source() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let (_src_tmp, src_paths) = temp_home_with_marker_tenant("source-marker");

            db_import(
                &dest_paths,
                src_paths.db_file.to_str().unwrap(),
                false,
                &mut yes,
            )
            .expect("assume_yes must let the import proceed");

            assert_eq!(
                marker_tenant_name(&dest_paths),
                "source-marker",
                "the destination must now hold the source's content"
            );
        }

        fn add_volume(
            paths: &crate::config::TapectlPaths,
            label: &str,
            status: &str,
            condition: &str,
        ) {
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                                      capacity_bytes, status, observed_condition)
                 VALUES (?1, ?2, 'lto', 'lto0', 'LTO-6', 2500000000000, ?3, ?4)",
                params![label, format!("uuid-of-{label}"), status, condition],
            )
            .unwrap();
        }

        /// The two catalogs of review 16 CP-2: the backup holds A2, E2, Q2,
        /// B2 sealed and R0 retired; the live catalog has since retired A2,
        /// erased E2 and quarantined Q2, and holds X9, retired, which the
        /// backup never knew.
        fn an_older_backup_and_a_live_catalog() -> (
            (tempfile::TempDir, crate::config::TapectlPaths),
            (tempfile::TempDir, crate::config::TapectlPaths),
        ) {
            let dest = temp_home_with_marker_tenant("dest-original");
            let src = temp_home_with_marker_tenant("source-marker");
            for (label, status) in [
                ("A2", "sealed"),
                ("E2", "sealed"),
                ("Q2", "sealed"),
                ("B2", "sealed"),
                ("R0", "retired"),
            ] {
                add_volume(&src.1, label, status, "ok");
            }
            for (label, status, condition) in [
                ("A2", "retired", "ok"),
                ("E2", "erased", "ok"),
                ("Q2", "sealed", "quarantined"),
                ("B2", "sealed", "ok"),
                ("R0", "retired", "ok"),
                ("X9", "retired", "ok"),
            ] {
                add_volume(&dest.1, label, status, condition);
            }
            (dest, src)
        }

        /// The facts that name `label` as a volume.
        fn naming<'a>(facts: &'a [String], label: &str) -> Vec<&'a String> {
            facts
                .iter()
                .filter(|f| f.contains(&format!("volume \"{label}\"")))
                .collect()
        }

        /// Review 16 CP-2 (Q-IMP (a), the CTO's ruling of 2026-12-22): an
        /// older backup holds as sealed a volume the live catalog has since
        /// retired, erased or quarantined, and the import makes it count as
        /// a copy again. Each such volume is a consent fact, with what the
        /// live catalog says of it; a volume the two agree on, and one the
        /// backup never held, are not.
        #[test]
        fn the_consent_lists_every_volume_the_import_returns_to_service() {
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            let mut asked: Vec<String> = Vec::new();
            let mut consent = |_: &str, facts: &[String]| -> Result<()> {
                asked = facts.to_vec();
                Ok(())
            };
            db_import(&dest, src.db_file.to_str().unwrap(), false, &mut consent)
                .expect("the import");
            for (label, word) in [("A2", "retired"), ("E2", "erased"), ("Q2", "quarantined")] {
                let facts = naming(&asked, label);
                assert_eq!(facts.len(), 1, "{label}: {asked:?}");
                assert!(facts[0].contains(word), "{label}: {}", facts[0]);
                assert!(facts[0].contains("counts as a copy again"), "{}", facts[0]);
            }
            for label in ["B2", "R0", "X9"] {
                assert!(naming(&asked, label).is_empty(), "{label}: {asked:?}");
            }
        }

        /// The same list comes back with the result, for the closing lines
        /// and `--json`, and the closing lines name each volume again with
        /// the command that says again what the replaced catalog said. A dry
        /// run lists the same volumes and replaces nothing.
        #[test]
        fn the_list_is_repeated_after_the_import_and_shown_by_a_dry_run() {
            let labels = |list: &Option<Vec<ReturnedToService>>| -> Vec<(String, String)> {
                list.as_ref()
                    .expect("the two catalogs were compared")
                    .iter()
                    .map(|v| (v.label.clone(), v.now.clone()))
                    .collect()
            };
            let expected = vec![
                ("A2".to_string(), "retired".to_string()),
                ("E2".to_string(), "erased".to_string()),
                ("Q2".to_string(), "quarantined".to_string()),
            ];

            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            let source = src.db_file.to_str().unwrap();
            match db_import(&dest, source, true, &mut not_given).expect("the dry run") {
                Import::Previewed {
                    returned_to_service,
                    ..
                } => assert_eq!(labels(&returned_to_service), expected),
                other => panic!("a dry run previews: {other:?}"),
            }
            let kept_any = fs::read_dir(&dest.home).unwrap().any(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tapectl-replaced-")
            });
            assert!(!kept_any, "the dry run replaced nothing");

            let returned = match db_import(&dest, source, false, &mut yes).expect("the import") {
                Import::Imported {
                    returned_to_service,
                    ..
                } => returned_to_service,
                other => panic!("an import imports: {other:?}"),
            };
            assert_eq!(labels(&returned), expected);
            let q2 = &returned.as_ref().unwrap()[2];
            assert_eq!(
                (q2.status.as_str(), q2.condition.as_str()),
                ("sealed", "quarantined"),
                "the status and the condition are the replaced catalog's own"
            );

            let lines =
                db_import_closing_lines(source, None, returned.as_deref(), &Untold::default());
            for (label, command) in [
                ("A2", "`tapectl volume retire A2`"),
                ("E2", "`tapectl cartridge mark-erased <CARTRIDGE>`"),
                ("Q2", "`tapectl volume verify Q2 --device <DEVICE>`"),
            ] {
                let named = naming(&lines, label);
                assert_eq!(named.len(), 1, "{label}: {lines:?}");
                assert!(named[0].contains(command), "{}", named[0]);
                assert!(named[0].contains("counts as a copy again"), "{}", named[0]);
            }
            let text = lines.join("\n");
            assert!(
                text.contains(
                    "BEFORE any `snapshot create`, `stage create`, `unit remove`, `volume retire`"
                ),
                "the order of work is said: {text}"
            );
        }

        /// The import is in the catalog it puts in place, before that is the
        /// live one: what file, which volumes came back and what the replaced
        /// catalog said of each, and that the file is a backup of it. The
        /// marks stay open through a second import of the same backup, which
        /// answers nothing (the live catalog has every one of them sealed by
        /// then), and are gone once the operator settles them. The backup
        /// itself is not written to.
        #[test]
        fn an_imported_catalog_says_so_until_settled() {
            use crate::db::marks::{self, Kind, COMPARED};
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            let source = src.db_file.to_str().unwrap();
            let marked = || -> Vec<(Kind, Option<String>, String)> {
                let conn = crate::db::open(&dest.db_file).unwrap();
                let mut all: Vec<_> = marks::open(&conn, None)
                    .unwrap()
                    .into_iter()
                    .map(|m| (m.kind, m.label, m.verdict))
                    .collect();
                all.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
                all
            };
            let returned = || {
                [("A2", "retired"), ("E2", "erased"), ("Q2", "quarantined")]
                    .map(|(l, was)| (Kind::ImportReturned, Some(l.to_string()), was.to_string()))
            };
            let kept = match db_import(&dest, source, false, &mut yes).expect("the import") {
                Import::Imported { kept, .. } => kept.expect("a catalog was replaced"),
                other => panic!("an import imports: {other:?}"),
            };
            let mut expected = vec![(Kind::Import, None, COMPARED.to_string())];
            expected.extend(returned());
            assert_eq!(marked(), expected);

            let conn = crate::db::open(&dest.db_file).unwrap();
            let file = fs::canonicalize(&src.db_file).unwrap();
            let (stamp, details): (String, String) = conn
                .query_row(
                    "SELECT field, details FROM events
                      WHERE entity_type = 'catalog' AND action = 'db_import' AND new_value = ?1",
                    [file.to_str().unwrap()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert!(kept.contains(&stamp), "one time names both: {stamp} {kept}");
            let record: marks::ImportRecord = serde_json::from_str(&details).unwrap();
            assert!(
                record.compared && record.detail.contains(&kept),
                "{record:?}"
            );
            for v in &record.returned {
                let label: String = conn
                    .query_row(
                        "SELECT label FROM volumes WHERE id = ?1",
                        [v.volume_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(label, v.label, "the id is the imported catalog's own");
            }
            let backup: String = conn
                .query_row(
                    "SELECT details FROM events WHERE action = 'db_backup' AND new_value = ?1",
                    [file.to_str().unwrap()],
                    |r| r.get(0),
                )
                .unwrap();
            let backup: serde_json::Value = serde_json::from_str(&backup).unwrap();
            assert_eq!(
                (backup["check"].as_str(), backup["keys_included"].as_bool()),
                (Some("ok"), Some(false)),
                "{backup}"
            );
            drop(conn);
            crate::db::with_read_only(&src.db_file, |c| {
                assert!(
                    marks::open(c, None).unwrap().is_empty(),
                    "the source is read only"
                );
                Ok(())
            })
            .unwrap();

            // The same backup again, over the catalog that says all of them
            // are sealed.
            std::thread::sleep(std::time::Duration::from_millis(1100));
            let mut asked: Vec<String> = Vec::new();
            let mut consent = |_: &str, facts: &[String]| -> Result<()> {
                asked = facts.to_vec();
                Ok(())
            };
            let again = match db_import(&dest, source, false, &mut consent).expect("again") {
                Import::Imported {
                    returned_to_service,
                    ..
                } => returned_to_service.expect("compared"),
                other => panic!("an import imports: {other:?}"),
            };
            assert_eq!(marked(), expected, "importing again answers nothing");
            assert!(again.iter().all(|v| v.carried), "{again:?}");
            // `--json`'s two words are what was said of it, not the live
            // catalog's `sealed` and `ok`, which are why it is listed.
            let said: Vec<_> = again
                .iter()
                .map(|v| (v.label.as_str(), v.status.as_str(), v.condition.as_str()))
                .collect();
            assert_eq!(
                said,
                [
                    ("A2", "retired", "ok"),
                    ("E2", "erased", "ok"),
                    ("Q2", "sealed", "quarantined")
                ]
            );
            for label in ["A2", "E2", "Q2"] {
                let named = naming(&asked, label);
                assert!(
                    named.len() == 1 && named[0].contains("an earlier import replaced"),
                    "{label}: {asked:?}"
                );
            }

            let conn = crate::db::open(&dest.db_file).unwrap();
            assert_eq!(marks::settle_imports(&conn).unwrap(), 1);
            assert!(marks::open(&conn, None).unwrap().is_empty());
            let settled: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = 'db_import_settled'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(settled, 1);
            drop(conn);
            std::thread::sleep(std::time::Duration::from_millis(1100));
            db_import(&dest, source, false, &mut yes).expect("a third time");
            assert_eq!(
                marked(),
                vec![(Kind::Import, None, COMPARED.to_string())],
                "what was settled is not raised again; the new import is its own"
            );
        }

        /// The record is written into the copy before the rename: when it
        /// cannot be, the live catalog is as it was, byte for byte, and
        /// nothing half-made is beside it.
        #[test]
        fn an_import_that_cannot_write_its_mark_changes_nothing() {
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            for (what, trigger) in [
                (
                    "the event",
                    "CREATE TRIGGER no_mark BEFORE INSERT ON events
                     WHEN NEW.action = 'db_import' BEGIN SELECT RAISE(ABORT, 'not today'); END;",
                ),
                (
                    "a mark",
                    "DROP TRIGGER no_mark;
                     CREATE TRIGGER no_mark BEFORE INSERT ON pending_marks
                     WHEN NEW.volume_id IS NOT NULL
                     BEGIN SELECT RAISE(ABORT, 'not today'); END;",
                ),
            ] {
                let conn = crate::db::open(&src.db_file).unwrap();
                conn.execute_batch(trigger).unwrap();
                drop(conn);
                let before = fs::read(&dest.db_file).unwrap();
                let err = db_import(&dest, src.db_file.to_str().unwrap(), false, &mut yes)
                    .expect_err(what);
                assert!(err.to_string().contains("not today"), "{what}: {err}");
                assert!(fs::read(&dest.db_file).unwrap() == before, "{what}");
                let left: Vec<String> = fs::read_dir(&dest.home)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                    .filter(|n| n.contains(".import-"))
                    .collect();
                assert!(left.is_empty(), "{what}: {left:?}");
                assert_eq!(marker_tenant_name(&dest), "dest-original");
                std::thread::sleep(std::time::Duration::from_millis(1100));
            }
        }

        /// A live catalog that cannot be read is the state `db import` is
        /// for, and nothing can be listed from it: the consent and the
        /// closing lines say so, and name nothing. Its kept copy does not
        /// read either, so the closing line does not send the operator to
        /// it, nor to `tapectl volume list`, which reads the imported
        /// catalog, where every such volume is sealed.
        #[test]
        fn a_live_catalog_that_cannot_be_read_says_the_list_could_not_be_made() {
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            fs::write(&dest.db_file, b"not a database at all, whatever its name").unwrap();
            let mut asked: Vec<String> = Vec::new();
            let mut consent = |_: &str, facts: &[String]| -> Result<()> {
                asked = facts.to_vec();
                Ok(())
            };
            let source = src.db_file.to_str().unwrap();
            let (returned, kept) =
                match db_import(&dest, source, false, &mut consent).expect("the import") {
                    Import::Imported {
                        returned_to_service,
                        kept,
                        ..
                    } => (returned_to_service, kept.expect("a catalog was replaced")),
                    other => panic!("an import imports: {other:?}"),
                };
            assert_eq!(returned, None);
            assert_eq!(not_compared(&asked).len(), 1, "{asked:?}");
            let lines = db_import_closing_lines(
                source,
                Some(&kept),
                returned.as_deref(),
                &Untold::default(),
            );
            let said = not_compared(&lines);
            assert_eq!(said.len(), 1, "{lines:?}");
            assert!(said[0].contains("does not read either"), "{}", said[0]);
            assert!(said[0].contains(&kept), "{}", said[0]);
            assert!(said[0].contains("from your own record"), "{}", said[0]);
            assert!(!lines.join("\n").contains("volume list"), "{lines:?}");
        }

        /// The lines that say nothing was compared.
        fn not_compared(lines: &[String]) -> Vec<&String> {
            lines
                .iter()
                .filter(|l| l.contains("be compared") || l.contains("to compare"))
                .collect()
        }

        /// Not compared, with a replaced catalog that reads (the backup, not
        /// the catalog, was what the comparison could not read): the closing
        /// line names the kept copy and the one query that shows what it
        /// said of each volume, and the kept copy answers that query.
        #[test]
        fn a_kept_catalog_that_reads_is_named_when_nothing_was_compared() {
            let ((_dt, dest), (_st, _src)) = an_older_backup_and_a_live_catalog();
            let kept = dest.db_file.to_str().unwrap();
            let lines = db_import_closing_lines("backup.db", Some(kept), None, &Untold::default());
            let said = not_compared(&lines);
            assert_eq!(said.len(), 1, "{lines:?}");
            assert!(
                said[0].contains(&format!(
                    "`sqlite3 -readonly '{kept}' \"SELECT label, status, observed_condition \
                     FROM volumes\"`"
                )),
                "{}",
                said[0]
            );
            assert!(!lines.join("\n").contains("volume list"), "{lines:?}");
            // The query it names, on the file it names.
            let conn = open_immutable(Path::new(kept)).unwrap();
            let rows: Vec<(String, String, String)> = conn
                .prepare("SELECT label, status, observed_condition FROM volumes ORDER BY label")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(
                rows.contains(&("Q2".into(), "sealed".into(), "quarantined".into())),
                "{rows:?}"
            );
        }

        /// No catalog where the import puts one is also "nothing compared":
        /// one may have been lost, with all it knew, and nothing here tells
        /// that from a home that never held one. `None` (JSON `null`), never
        /// an empty list, which says a comparison found nothing; and one
        /// line, worded for both, in the dry run, the consent and the
        /// closing lines.
        #[test]
        fn no_catalog_to_replace_is_not_compared_and_is_said_for_a_lost_one_and_a_new_home() {
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            for suffix in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(with_sidecar(&dest.db_file, suffix));
            }
            let source = src.db_file.to_str().unwrap();
            match db_import(&dest, source, true, &mut not_given).expect("the dry run") {
                Import::Previewed {
                    returned_to_service,
                    later_changes_unread,
                    ..
                } => assert_eq!((returned_to_service, later_changes_unread), (None, None)),
                other => panic!("a dry run previews: {other:?}"),
            }
            let mut asked: Vec<String> = Vec::new();
            let mut consent = |_: &str, facts: &[String]| -> Result<()> {
                asked = facts.to_vec();
                Ok(())
            };
            let (returned, kept) =
                match db_import(&dest, source, false, &mut consent).expect("the import") {
                    Import::Imported {
                        returned_to_service,
                        kept,
                        ..
                    } => (returned_to_service, kept),
                    other => panic!("an import imports: {other:?}"),
                };
            assert_eq!((returned.clone(), kept.clone()), (None, None));
            let fact = not_compared(&asked);
            assert_eq!(fact.len(), 1, "{asked:?}");
            assert!(fact[0].contains("there is none"), "{}", fact[0]);
            assert!(fact[0].contains("never held a catalog"), "{}", fact[0]);
            let lines = db_import_closing_lines(
                source,
                kept.as_deref(),
                returned.as_deref(),
                &Untold::default(),
            );
            let said = not_compared(&lines);
            assert_eq!(said.len(), 1, "{lines:?}");
            assert!(said[0].contains("If one was lost"), "{}", said[0]);
            assert!(said[0].contains("never held a catalog"), "{}", said[0]);
            assert!(!lines.join("\n").contains("volume list"), "{lines:?}");
        }

        /// What one real import of `src` over `dest` asked, and the verdict
        /// of its open mark: `compared` or `not_compared`.
        fn asked_and_verdict(
            dest: &crate::config::TapectlPaths,
            src: &crate::config::TapectlPaths,
        ) -> (Vec<String>, String) {
            // The kept copy is named to the second.
            std::thread::sleep(std::time::Duration::from_millis(1100));
            let mut asked: Vec<String> = Vec::new();
            let mut consent = |_: &str, facts: &[String]| -> Result<()> {
                asked = facts.to_vec();
                Ok(())
            };
            db_import(dest, src.db_file.to_str().unwrap(), false, &mut consent)
                .expect("the import");
            let conn = crate::db::open(&dest.db_file).unwrap();
            let marks = crate::db::marks::open(&conn, None).unwrap();
            let verdict = marks
                .iter()
                .filter(|m| m.kind == crate::db::marks::Kind::Import)
                .max_by_key(|m| m.subject.clone())
                .expect("the import is open")
                .verdict
                .clone();
            (asked, verdict)
        }

        fn no_record(facts: &[String]) -> Vec<&String> {
            facts
                .iter()
                .filter(|f| f.contains("holds no record of"))
                .collect()
        }

        /// Runbook C imports the kit's catalog into the home `init` has just
        /// made: a catalog that reads and knows none of the kit's volumes.
        /// It cannot say whether one was given up since, so the import is
        /// not compared, and says why; with one unrelated volume in it, the
        /// same. A catalog that has every volume of the backup is compared.
        #[test]
        fn a_catalog_that_never_held_the_volumes_is_not_compared() {
            use crate::db::marks::{COMPARED, NOT_COMPARED};
            for unrelated in [false, true] {
                let ((_dt, _), (_st, src)) = an_older_backup_and_a_live_catalog();
                let (_nt, anew) = temp_home_with_marker_tenant("made-anew");
                if unrelated {
                    add_volume(&anew, "Z1", "sealed", "ok");
                }
                let (asked, verdict) = asked_and_verdict(&anew, &src);
                assert_eq!(verdict, NOT_COMPARED, "unrelated volume: {unrelated}");
                let said = no_record(&asked);
                assert_eq!(said.len(), 1, "{asked:?}");
                // R0 is retired in the backup: no copy, and no question.
                assert!(
                    said[0].contains("volumes \"A2\", \"B2\", \"E2\" and 1 more"),
                    "{}",
                    said[0]
                );
                assert!(not_compared(&asked).is_empty(), "{asked:?}");
            }

            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            let (asked, verdict) = asked_and_verdict(&dest, &src);
            assert_eq!(verdict, COMPARED);
            assert!(no_record(&asked).is_empty(), "{asked:?}");
        }

        /// A volume is the same one by its uuid, or by its label where one
        /// catalog has no uuid for it: a label used again is another volume.
        #[test]
        fn a_volume_is_on_record_by_its_uuid_else_its_label() {
            use crate::db::marks::{COMPARED, NOT_COMPARED};
            for (uuid, expected) in [
                (Some("uuid-of-A2"), COMPARED),
                (None, COMPARED),
                (Some("uuid-of-another"), NOT_COMPARED),
            ] {
                let (_st, src) = temp_home_with_marker_tenant("source-marker");
                let (_dt, dest) = temp_home_with_marker_tenant("dest-original");
                add_volume(&src, "A2", "sealed", "ok");
                add_volume(&dest, "A2", "retired", "ok");
                let conn = crate::db::open(&dest.db_file).unwrap();
                conn.execute("UPDATE volumes SET uuid = ?1", [uuid])
                    .unwrap();
                drop(conn);
                let (asked, verdict) = asked_and_verdict(&dest, &src);
                assert_eq!(verdict, expected, "{uuid:?}: {asked:?}");
                assert_eq!(
                    naming(&asked, "A2").len(),
                    1,
                    "found given up, or not on record: {uuid:?} {asked:?}"
                );
            }
        }

        /// What was found given up is listed all the same, beside what is
        /// not on record; importing again over that answers neither; and one
        /// `db settle-import` clears all of it.
        #[test]
        fn what_is_found_and_what_is_not_on_record_stand_side_by_side_until_settled() {
            use crate::db::marks::{self, UnsettledImports, COMPARED, NOT_COMPARED};
            let ((_dt, _), (_st, src)) = an_older_backup_and_a_live_catalog();
            let (_nt, dest) = temp_home_with_marker_tenant("made-anew");
            add_volume(&dest, "A2", "retired", "ok");
            let open = || {
                let conn = crate::db::open(&dest.db_file).unwrap();
                UnsettledImports::of(&marks::open(&conn, None).unwrap())
            };
            let found = [("A2".to_string(), "retired".to_string())];

            let (asked, verdict) = asked_and_verdict(&dest, &src);
            assert_eq!(verdict, NOT_COMPARED);
            assert_eq!(naming(&asked, "A2").len(), 1, "{asked:?}");
            assert_eq!(no_record(&asked).len(), 1, "{asked:?}");
            assert_eq!(open().unwrap().in_doubt, found);

            // Every volume is on record now, and the doubt is kept.
            let (asked, verdict) = asked_and_verdict(&dest, &src);
            assert_eq!(verdict, NOT_COMPARED);
            assert!(no_record(&asked).is_empty(), "{asked:?}");
            let kept = asked
                .iter()
                .filter(|f| f.contains("stays unknown after this one"))
                .count();
            assert_eq!(kept, 1, "{asked:?}");
            let still = open().unwrap();
            assert_eq!(still.in_doubt, found);
            assert!(still.not_compared());

            let settle = || {
                let conn = crate::db::open(&dest.db_file).unwrap();
                marks::settle_imports(&conn).unwrap()
            };
            assert_eq!(settle(), 1);
            assert_eq!(open(), None, "settled");

            // A newer backup over an older catalog: it knows a tape this one
            // does not.
            add_volume(&src, "N9", "sealed", "ok");
            let (asked, verdict) = asked_and_verdict(&dest, &src);
            assert_eq!(verdict, NOT_COMPARED);
            assert!(
                no_record(&asked)[0].contains("no record of volume \"N9\", sealed in"),
                "{asked:?}"
            );
            assert_eq!(settle(), 1);
            assert_eq!(open(), None, "settled");
            let (_, verdict) = asked_and_verdict(&dest, &src);
            assert_eq!(verdict, COMPARED, "every volume on record, none in doubt");
        }

        /// The names in `home`, sorted, with each file's length.
        fn listing(home: &Path) -> Vec<(String, u64)> {
            let mut names: Vec<(String, u64)> = fs::read_dir(home)
                .unwrap()
                .map(|e| e.unwrap())
                .map(|e| {
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        e.metadata().unwrap().len(),
                    )
                })
                .collect();
            names.sort();
            names
        }

        /// A dry run holds no lock and makes nothing beside the live
        /// catalog. A change still only in the catalog's `-wal` (here: B2
        /// retired by a session that is still open) is read when the `-shm`
        /// is there too, through an ordinary read-only open that makes and
        /// removes nothing. With the `-wal` alone (copied to another home
        /// without its `-shm`), reading it would make one: the main file is
        /// read alone, the change is missed, and the dry run says later
        /// changes may be missing.
        #[test]
        fn a_dry_run_reads_the_wal_beside_its_shm_and_says_so_where_it_cannot() {
            let labels = |list: &Option<Vec<ReturnedToService>>| -> Vec<String> {
                list.as_ref()
                    .expect("compared")
                    .iter()
                    .map(|v| v.label.clone())
                    .collect()
            };
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            let source = src.db_file.to_str().unwrap();
            let session = crate::db::open(&dest.db_file).unwrap();
            session
                .execute(
                    "UPDATE volumes SET status = 'retired' WHERE label = 'B2'",
                    [],
                )
                .unwrap();
            let wal = with_sidecar(&dest.db_file, "-wal");
            assert!(
                fs::metadata(&wal).unwrap().len() > 0,
                "the change is in the -wal"
            );
            assert!(with_sidecar(&dest.db_file, "-shm").exists());

            // The catalog as it is on disk, without its -shm, in a home of
            // its own (and, in a third, with it: what a killed session
            // leaves, no connection open).
            let (_ot, only_wal) = temp_home_with_marker_tenant("only-wal");
            let (_lt, leftover) = temp_home_with_marker_tenant("leftover");
            for (home, suffixes) in [
                (&only_wal, &["", "-wal"][..]),
                (&leftover, &["", "-wal", "-shm"][..]),
            ] {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = fs::remove_file(with_sidecar(&home.db_file, suffix));
                }
                for suffix in suffixes {
                    fs::copy(
                        with_sidecar(&dest.db_file, suffix),
                        with_sidecar(&home.db_file, suffix),
                    )
                    .unwrap();
                }
            }

            for (home, what) in [(&dest, "a session open"), (&leftover, "left over")] {
                let before = listing(&home.home);
                match db_import(home, source, true, &mut not_given).expect("the dry run") {
                    Import::Previewed {
                        returned_to_service,
                        later_changes_unread,
                        ..
                    } => {
                        assert_eq!(
                            labels(&returned_to_service),
                            ["A2", "B2", "E2", "Q2"],
                            "{what}: the change in the -wal is read"
                        );
                        assert_eq!(later_changes_unread, None, "{what}");
                    }
                    other => panic!("a dry run previews: {other:?}"),
                }
                assert_eq!(
                    listing(&home.home),
                    before,
                    "{what}: nothing made or removed"
                );
            }

            let before = listing(&only_wal.home);
            match db_import(&only_wal, source, true, &mut not_given).expect("the dry run") {
                Import::Previewed {
                    returned_to_service,
                    later_changes_unread,
                    ..
                } => {
                    assert_eq!(
                        labels(&returned_to_service),
                        ["A2", "E2", "Q2"],
                        "the main file alone: B2's retirement is missed"
                    );
                    let said = later_changes_unread.expect("and that is said");
                    assert!(said.contains("tapectl.db-wal is not empty"), "{said}");
                    assert!(said.contains("is missing here"), "{said}");
                }
                other => panic!("a dry run previews: {other:?}"),
            }
            assert_eq!(listing(&only_wal.home), before, "no -shm is made");

            // The real run reads the -wal under the locks, with or without
            // a -shm, and lists B2.
            drop(session);
            match db_import(&only_wal, source, false, &mut yes).expect("the import") {
                Import::Imported {
                    returned_to_service,
                    ..
                } => assert_eq!(labels(&returned_to_service), ["A2", "B2", "E2", "Q2"]),
                other => panic!("an import imports: {other:?}"),
            }
        }

        fn add_cartridge_holding(
            paths: &crate::config::TapectlPaths,
            barcode: &str,
            status: &str,
            volume: &str,
        ) {
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES (?1, 'LTO-6', 2500000000000, ?2)",
                params![barcode, status],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, unmounted_at)
                 SELECT c.id, v.id, CASE WHEN v.status = 'erased' THEN datetime('now') END
                 FROM cartridges c, volumes v WHERE c.barcode = ?1 AND v.label = ?2",
                params![barcode, volume],
            )
            .unwrap();
        }

        /// The closing line of an erased volume names `cartridge
        /// mark-erased` alone, by the cartridge's barcode, and only for a
        /// cartridge that was not written again: `mark-erased` records
        /// erased whatever volume the catalog has on the cartridge, which is
        /// the newer one once its tape is rebuilt. And a cartridge the
        /// replaced catalog had retired for good, which the backup holds in
        /// use, is named with `cartridge retire` (ADR-0011: the import must
        /// not quietly make an unfit medium usable).
        #[test]
        fn an_erased_volumes_line_is_conditional_and_a_retired_cartridge_is_named() {
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            for (barcode, volume) in [("CE", "E2"), ("CA", "A2"), ("CQ", "Q2")] {
                add_cartridge_holding(&src, barcode, "in_use", volume);
            }
            add_cartridge_holding(&dest, "CE", "retired_permanent", "E2");
            add_cartridge_holding(&dest, "CA", "retired_permanent", "A2");
            add_cartridge_holding(&dest, "CQ", "in_use", "Q2");
            let source = src.db_file.to_str().unwrap();
            let returned = match db_import(&dest, source, false, &mut yes).expect("the import") {
                Import::Imported {
                    returned_to_service,
                    ..
                } => returned_to_service.expect("compared"),
                other => panic!("an import imports: {other:?}"),
            };
            let of = |label: &str| returned.iter().find(|v| v.label == label).unwrap();
            assert_eq!(
                (of("E2").cartridge.as_deref(), of("E2").cartridge_unretired),
                (Some("CE"), true)
            );
            assert_eq!(
                (of("A2").cartridge.as_deref(), of("A2").cartridge_unretired),
                (Some("CA"), true)
            );
            assert_eq!(
                (of("Q2").cartridge.as_deref(), of("Q2").cartridge_unretired),
                (Some("CQ"), false)
            );

            let lines = db_import_closing_lines(source, None, Some(&returned), &Untold::default());
            let e2 = naming(&lines, "E2")[0];
            assert!(
                e2.contains("Only if its cartridge was not written again"),
                "{e2}"
            );
            assert!(e2.contains("`tapectl cartridge mark-erased CE`"), "{e2}");
            assert!(!e2.contains("volume retire"), "{e2}");
            assert!(
                e2.contains("`tapectl cartridge retire CE` says so again, after the `mark-erased`"),
                "{e2}"
            );
            let a2 = naming(&lines, "A2")[0];
            assert!(
                a2.contains(
                    "`tapectl cartridge retire CA` says so again, and retires the volume with it"
                ),
                "{a2}"
            );
            assert!(!a2.contains("volume retire"), "{a2}");
            let q2 = naming(&lines, "Q2")[0];
            assert!(
                q2.contains("`tapectl volume verify Q2 --device <DEVICE>`"),
                "{q2}"
            );
            assert!(!q2.contains("cartridge retire"), "{q2}");

            // A cartridge that is retired for good in the backup too is not
            // made usable by the import, and is not named.
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            add_cartridge_holding(&src, "CA", "retired_permanent", "A2");
            add_cartridge_holding(&dest, "CA", "retired_permanent", "A2");
            let returned =
                match db_import(&dest, src.db_file.to_str().unwrap(), true, &mut not_given)
                    .expect("the dry run")
                {
                    Import::Previewed {
                        returned_to_service,
                        ..
                    } => returned_to_service.expect("compared"),
                    other => panic!("a dry run previews: {other:?}"),
                };
            let a2 = returned.iter().find(|v| v.label == "A2").unwrap();
            assert!(!a2.cartridge_unretired);

            // Review 16's second delta, item 5: a cartridge relabelled since
            // the backup. The commands run on the imported catalog, which
            // knows it by its older barcode: that is the one named, and its
            // permanent retirement, undone by the import, is still found.
            let ((_dt, dest), (_st, src)) = an_older_backup_and_a_live_catalog();
            add_cartridge_holding(&src, "OLD-E", "in_use", "E2");
            add_cartridge_holding(&dest, "NEW-E", "retired_permanent", "E2");
            let source = src.db_file.to_str().unwrap();
            let returned = match db_import(&dest, source, false, &mut yes).expect("the import") {
                Import::Imported {
                    returned_to_service,
                    ..
                } => returned_to_service.expect("compared"),
                other => panic!("an import imports: {other:?}"),
            };
            let e2 = returned.iter().find(|v| v.label == "E2").unwrap();
            assert_eq!(
                (e2.cartridge.as_deref(), e2.cartridge_unretired),
                (Some("OLD-E"), true)
            );
            let lines = db_import_closing_lines(source, None, Some(&returned), &Untold::default());
            let said = naming(&lines, "E2")[0];
            assert!(
                said.contains("`tapectl cartridge mark-erased OLD-E`"),
                "{said}"
            );
            assert!(said.contains("`tapectl cartridge retire OLD-E`"), "{said}");
            assert!(!said.contains("NEW-E"), "{said}");
            // The barcode named is one the imported catalog holds.
            let imported = crate::db::open(&dest.db_file).unwrap();
            let known: i64 = imported
                .query_row(
                    "SELECT COUNT(*) FROM cartridges WHERE barcode = 'OLD-E'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(known, 1);
        }

        /// Issue #530: the copy of what `db import` replaces is made and
        /// synced BEFORE the replacement. Stopped between the two, as a
        /// killed process stops there, the live catalog is as it was and
        /// the kept copy is whole; nothing half-built is left beside them.
        #[test]
        fn stopped_between_the_kept_copy_and_the_replacement_loses_nothing() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let (_src_tmp, src_paths) = temp_home_with_marker_tenant("source-marker");

            let err = db_import_stepping(
                &dest_paths,
                src_paths.db_file.to_str().unwrap(),
                false,
                &mut yes,
                &mut || Err(TapectlError::Other("killed here".to_string())),
            )
            .expect_err("the import was stopped");
            assert!(err.to_string().contains("killed here"), "{err}");

            let names: Vec<String> = fs::read_dir(&dest_paths.home)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            let kept: Vec<&String> = names
                .iter()
                .filter(|n| n.starts_with("tapectl-replaced-") && n.ends_with(".db"))
                .collect();
            assert_eq!(kept.len(), 1, "{names:?}");
            assert!(
                !names.iter().any(|n| n.contains(".import-")),
                "nothing half-built: {names:?}"
            );
            let kept_conn = rusqlite::Connection::open_with_flags(
                dest_paths.home.join(kept[0]),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let kept_name: String = kept_conn
                .query_row("SELECT name FROM tenants LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(kept_name, "dest-original", "the kept copy is whole");
            assert_eq!(
                marker_tenant_name(&dest_paths),
                "dest-original",
                "the live catalog is as it was"
            );
        }

        #[test]
        fn missing_source_errors_before_touching_anything() {
            let (_dest_tmp, dest_paths) = temp_home_with_marker_tenant("dest-original");
            let err = db_import(
                &dest_paths,
                "/nonexistent/path/to/nowhere.db",
                false,
                &mut yes,
            )
            .expect_err("a missing import source must error");
            assert!(err.to_string().contains("not found"), "{err}");
            assert_eq!(
                marker_tenant_name(&dest_paths),
                "dest-original",
                "a rejected import must not touch the destination"
            );
        }
    }

    /// A-3 (#613; ADR-0012 items 316 and 326): `db import` takes and holds
    /// the locks a session holds (the staging admission lock, every drive
    /// lock, the session lock of every volume and the staging lock of every
    /// stage set) across the replace, and refuses, changing nothing, while
    /// any of them is held. A held lock here is a second open file
    /// description's `flock`, which conflicts with the import's even inside
    /// one process, as a second process's would.
    mod db_import_locks {
        use super::*;
        use crate::staging::lock;
        use nix::fcntl::{Flock, FlockArg};

        const LABEL: &str = "L6-LIVE";

        /// A home whose catalog names one volume, `LABEL`, and one tenant
        /// `marker`; returns its volume id too.
        fn home(marker: &str) -> (TempDir, TapectlPaths, i64) {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().to_path_buf());
            paths.ensure_dirs().unwrap();
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
                params![marker],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
                params![LABEL],
            )
            .unwrap();
            let volume_id = conn.last_insert_rowid();
            drop(conn);
            (tmp, paths, volume_id)
        }

        fn marker(paths: &TapectlPaths) -> String {
            let conn = rusqlite::Connection::open_with_flags(
                &paths.db_file,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            conn.query_row("SELECT name FROM tenants LIMIT 1", [], |r| r.get(0))
                .unwrap()
        }

        fn kept_copies(paths: &TapectlPaths) -> Vec<String> {
            fs::read_dir(&paths.home)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("tapectl-replaced-") || n.contains(".import-"))
                .collect()
        }

        /// An exclusive `flock` on `path` (created) through a file
        /// description of its own: a session's hold, as another process has it.
        fn hold(path: &Path) -> Flock<fs::File> {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
                .unwrap();
            Flock::lock(f, FlockArg::LockExclusiveNonblock).unwrap()
        }

        /// Whether `path`'s lock can be taken now (and is let go at once).
        fn free(path: &Path) -> bool {
            let f = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
                .unwrap();
            Flock::lock(f, FlockArg::LockExclusiveNonblock).is_ok()
        }

        fn import(dest: &TapectlPaths, src: &TapectlPaths) -> Result<()> {
            db_import(dest, src.db_file.to_str().unwrap(), false, &mut yes).map(|_| ())
        }

        /// The refusal: names the lock and this process as its holder, says
        /// nothing changed; the live catalog is as it was and no kept copy
        /// was made.
        fn assert_refused(err: TapectlError, dest: &TapectlPaths, names: &str) {
            let text = err.to_string();
            assert!(text.contains("db import refused"), "{text}");
            assert!(text.contains(names), "names the lock: {text}");
            assert!(
                text.contains(&format!("pid {}", std::process::id())),
                "names the holder: {text}"
            );
            assert!(text.contains("Nothing was changed"), "{text}");
            assert_eq!(marker(dest), "dest-original", "the catalog is unchanged");
            assert!(kept_copies(dest).is_empty(), "{:?}", kept_copies(dest));
        }

        /// A `volume write` holds its volume's session lock for the whole
        /// session: the import is refused.
        #[test]
        fn a_held_volume_lock_refuses_and_changes_nothing() {
            let (_d, dest, volume_id) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let holder = crate::db::open(&dest.db_file).unwrap();
            let held = lock::acquire_volume(&holder, volume_id, LABEL).unwrap();
            let err = import(&dest, &src).expect_err("a live session refuses the import");
            assert_refused(err, &dest, LABEL);
            drop(held);
            drop(holder);
            import(&dest, &src).expect("the lock let go, the import runs");
            assert_eq!(marker(&dest), "source-marker");
        }

        /// A `stage create` passes the admission lock: held, the import is
        /// refused.
        #[test]
        fn a_held_admission_lock_refuses_and_changes_nothing() {
            let (_d, dest, _) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let held = hold(&lock::admission_lock_path(&dest.db_file));
            let err = import(&dest, &src).expect_err("a stage being admitted refuses it");
            assert_refused(err, &dest, "admission");
            drop(held);
            import(&dest, &src).expect("the lock let go, the import runs");
        }

        /// Every tape session holds its drive's lock: held, the import is
        /// refused.
        #[test]
        fn a_held_drive_lock_refuses_and_changes_nothing() {
            let (_d, dest, _) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let held = hold(&lock::drive_lock_path(&dest.db_file, "/dev/nst7"));
            let err = import(&dest, &src).expect_err("a tape session refuses it");
            assert_refused(err, &dest, "drive-nst7.lock");
            drop(held);
            import(&dest, &src).expect("the lock let go, the import runs");
        }

        /// A `stage create` holds its stage set's lock while it stages.
        #[test]
        fn a_held_stage_lock_refuses_and_changes_nothing() {
            let (_d, dest, _) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let held = lock::acquire(&dest.db_file, 41).unwrap();
            let err = import(&dest, &src).expect_err("a stage in progress refuses it");
            assert_refused(err, &dest, "stage set 41");
            drop(held);
            import(&dest, &src).expect("the lock let go, the import runs");
        }

        /// The control: every kind of lockfile is there and none is held;
        /// the import runs.
        #[test]
        fn lockfiles_nobody_holds_do_not_refuse() {
            let (_d, dest, volume_id) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            drop(hold(&lock::admission_lock_path(&dest.db_file)));
            drop(hold(&lock::drive_lock_path(&dest.db_file, "/dev/nst7")));
            drop(hold(&lock::volume_lock_path(&dest.db_file, volume_id)));
            drop(lock::acquire(&dest.db_file, 41).unwrap());
            import(&dest, &src).expect("no live session, no refusal");
            assert_eq!(marker(&dest), "source-marker");
            assert_eq!(kept_copies(&dest).len(), 1);
        }

        /// The locks are held across the replace: at the seam between the
        /// kept copy and the rename, a second take of each fails; once the
        /// import is done, each is free again.
        #[test]
        fn the_locks_are_held_across_the_replace() {
            let (_d, dest, volume_id) = home("dest-original");
            let (_s, src, _) = home("source-marker");
            let drive = lock::drive_lock_path(&dest.db_file, "/dev/nst7");
            drop(hold(&drive));
            drop(lock::acquire(&dest.db_file, 41).unwrap());
            let paths = [
                lock::admission_lock_path(&dest.db_file),
                drive,
                lock::volume_lock_path(&dest.db_file, volume_id),
                lock::lock_path(&dest.db_file, 41),
            ];
            let mut seen = Vec::new();
            db_import_stepping(
                &dest,
                src.db_file.to_str().unwrap(),
                false,
                &mut yes,
                &mut || {
                    seen = paths.iter().map(|p| free(p)).collect();
                    Ok(())
                },
            )
            .expect("imported");
            assert_eq!(seen, [false; 4], "held at the seam: {paths:?}");
            assert_eq!(marker(&dest), "source-marker");
            for p in &paths {
                assert!(free(p), "let go after the import: {}", p.display());
            }
        }

        /// The live catalog is read as an immutable file: the volumes it
        /// names are found, under a path with `%`, `?` and `#` too, and no
        /// `-wal` or `-shm` is made (and removed) beside a catalog a session
        /// may be opening in that moment.
        #[test]
        fn the_live_catalog_is_read_without_a_sidecar() {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join("odd %3f?#home"));
            paths.ensure_dirs().unwrap();
            let conn = crate::db::open(&paths.db_file).unwrap();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                params![LABEL],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            drop(conn);
            let listing = || {
                let mut names: Vec<String> = fs::read_dir(&paths.home)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                names
            };
            let before = listing();
            assert_eq!(
                volumes_the_live_catalog_names(&paths.db_file),
                vec![(id, LABEL.to_string())]
            );
            assert_eq!(listing(), before, "nothing made beside the catalog");
            assert!(
                volumes_the_live_catalog_names(&paths.home.join("none.db")).is_empty(),
                "no catalog names no volume"
            );
        }

        /// Item 316: `db import`'s closing lines name `catalog rebuild
        /// --from-volume`, for the tapes written after the imported backup.
        #[test]
        fn the_closing_lines_name_catalog_rebuild_for_later_tapes() {
            let lines = db_import_closing_lines(
                "old.db",
                Some("/h/tapectl-replaced-x.db"),
                Some(&[]),
                &Untold::default(),
            );
            let text = lines.join("\n");
            assert!(text.contains("database imported from old.db"), "{text}");
            assert!(text.contains("/h/tapectl-replaced-x.db"), "{text}");
            assert!(
                text.contains("tapectl catalog rebuild --from-volume --device"),
                "{text}"
            );
            assert!(text.contains("written after"), "{text}");
            let lines = db_import_closing_lines("old.db", None, Some(&[]), &Untold::default());
            assert!(
                lines.join("\n").contains("catalog rebuild --from-volume"),
                "{lines:?}"
            );
        }
    }

    /// Issue #40: `db backup` used to copy the entire private-key
    /// directory to `<dest>.keys` unconditionally — no flag, no warning,
    /// no way to get a keys-free backup. `--include-keys` makes that
    /// opt-in (default off). Paired with issue #41's directory-mode fix:
    /// the `.keys` destination directory itself must be 0700 (the `.key`
    /// files inside were already 0600 even before this fix, since
    /// `fs::copy` preserves `crypto::keys::save_secret_key`'s mode).
    mod db_backup_keys {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn mode_of(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        /// A fresh tapectl home with one real generated tenant keypair, so
        /// there's actual key material under `keys_dir` to (not) copy, and
        /// a real sqlite `tapectl.db` for `db_backup`'s `Connection::open`
        /// to read from.
        fn temp_home_with_a_key() -> (TempDir, TapectlPaths) {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
            paths.ensure_dirs().unwrap();
            crate::crypto::keys::generate_and_save(&paths.keys_dir, "alice", "primary").unwrap();
            drop(crate::db::open(&paths.db_file).unwrap());
            (tmp, paths)
        }

        #[test]
        fn without_include_keys_copies_the_db_but_no_keys() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let report = db_backup(&paths, dest.to_str().unwrap(), false, false)
                .unwrap()
                .copied()
                .expect("a real backup reports what it copied");

            assert!(dest.exists(), "the database copy itself must still happen");
            assert_eq!(
                report.keys_dir, None,
                "no keys directory to report without --include-keys"
            );
            // #310: the size of what was copied is the file it wrote.
            assert_eq!(report.db_bytes, fs::metadata(&dest).unwrap().len());
            assert!(report.db_bytes > 0);
            assert_eq!(report.keys_bytes, 0);
            let keys_backup = dest.with_extension("keys");
            assert!(
                !keys_backup.exists(),
                "without --include-keys, no .keys directory should be created at all"
            );
        }

        #[test]
        fn with_include_keys_copies_keys_dir_0700_and_key_files_stay_0600() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let report = db_backup(&paths, dest.to_str().unwrap(), true, false)
                .unwrap()
                .copied()
                .expect("a real backup reports what it copied");

            let keys_backup = dest.with_extension("keys");
            assert!(keys_backup.is_dir(), ".keys directory should be created");
            assert_eq!(
                report.keys_dir.as_deref(),
                Some(keys_backup.as_path()),
                "db_backup must report the directory it copied the keys to (issue #350)"
            );
            // #310: the keys' size is the sum of the files copied.
            let on_disk: u64 = fs::read_dir(&keys_backup)
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum();
            assert!(on_disk > 0);
            assert_eq!(report.keys_bytes, on_disk);
            assert_eq!(report.db_bytes, fs::metadata(&dest).unwrap().len());
            assert_eq!(
                mode_of(&keys_backup),
                0o700,
                ".keys directory should be 0700"
            );

            let mut found_key_file = false;
            for entry in fs::read_dir(&keys_backup).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name().to_string_lossy().ends_with(".age.key") {
                    found_key_file = true;
                    assert_eq!(
                        mode_of(&entry.path()),
                        0o600,
                        "{:?} should be 0600",
                        entry.file_name()
                    );
                }
            }
            assert!(
                found_key_file,
                "fixture should have produced at least one .age.key file to check"
            );
        }

        /// OQ20 (ADR-0012 item 210): a backup never overwrites a file. Until
        /// 1.9.0 an existing destination was written over (and tightened to
        /// 0600, issue #459 item 4); it is refused now, by name, and left
        /// exactly as it was, dry run included.
        #[test]
        fn an_existing_backup_file_is_refused_and_left_as_it_was() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");
            fs::write(&dest, b"an older backup").unwrap();
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).unwrap();

            for dry_run in [true, false] {
                let err = db_backup(&paths, dest.to_str().unwrap(), false, dry_run)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains(&format!("{} exists: name another file", dest.display())),
                    "dry_run={dry_run}: {err}"
                );
            }
            assert_eq!(fs::read(&dest).unwrap(), b"an older backup");
            assert_eq!(mode_of(&dest), 0o644, "not touched at all");

            // A dangling symlink is a file there too.
            let link = dest_tmp.path().join("link.db");
            std::os::unix::fs::symlink(dest_tmp.path().join("nowhere"), &link).unwrap();
            let err = db_backup(&paths, link.to_str().unwrap(), false, false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("exists: name another file"), "{err}");
            assert!(!dest_tmp.path().join("nowhere").exists());
        }

        /// A copy that fails removes the file it created, so running the
        /// same command again is not refused as "exists" by the leftover.
        #[test]
        fn a_failed_copy_leaves_no_file_behind() {
            let (_tmp, paths) = temp_home_with_a_key();
            fs::write(&paths.db_file, b"not a database at all, and long enough").unwrap();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let err = db_backup(&paths, dest.to_str().unwrap(), false, false)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("exists"), "the copy itself failed: {err}");
            assert!(!dest.exists(), "the failed copy's file was removed");
        }

        /// ...and with `--include-keys`, neither is the keys directory
        /// beside it.
        #[test]
        fn an_existing_keys_directory_is_refused_with_include_keys() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");
            fs::create_dir(dest_tmp.path().join("backup.keys")).unwrap();

            let err = db_backup(&paths, dest.to_str().unwrap(), true, false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("backup.keys exists"), "{err}");
            assert!(!dest.exists(), "nothing was written");
            // Without the flag the keys directory is not the backup's.
            db_backup(&paths, dest.to_str().unwrap(), false, false)
                .unwrap()
                .copied()
                .expect("a real backup");
            assert!(dest.exists());
        }

        /// OQ20: a directory gets `tapectl-YYYYmmddTHHMMSSZ.db`, the
        /// scheduled backup's name; a file path is itself.
        #[test]
        fn a_directory_gets_the_scheduled_backups_dated_name() {
            use chrono::TimeZone;
            let dir = TempDir::new().unwrap();
            let at = chrono::Utc
                .with_ymd_and_hms(2026, 11, 4, 10, 30, 5)
                .unwrap();
            assert_eq!(
                backup_file(dir.path(), at),
                dir.path().join("tapectl-20261104T103005Z.db")
            );
            let file = dir.path().join("mine.db");
            assert_eq!(backup_file(&file, at), file);

            let (_tmp, paths) = temp_home_with_a_key();
            let report = db_backup(&paths, dir.path().to_str().unwrap(), true, false)
                .unwrap()
                .copied()
                .expect("a real backup");
            let name = report
                .file
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            assert_eq!(report.file.parent(), Some(dir.path()));
            assert!(
                name.len() == "tapectl-YYYYmmddTHHMMSSZ.db".len()
                    && name.starts_with("tapectl-")
                    && name.ends_with("Z.db"),
                "{name}"
            );
            assert!(report.file.is_file());
            assert_eq!(mode_of(&report.file), 0o600);
            assert_eq!(
                report.keys_dir.as_deref(),
                Some(report.file.with_extension("keys").as_path())
            );
        }

        /// ADR-0012 item 365 (Q14, review 15 B9-1): `db backup DIR --keep N`
        /// keeps the newest N dated backups in DIR, the one just written
        /// always among them, and removes the older ones with their `.keys`
        /// siblings. A file of any other name is never a candidate; a dry
        /// run names what it would remove and removes nothing.
        #[test]
        fn keep_prunes_the_oldest_dated_backups_and_nothing_else() {
            let dir = TempDir::new().unwrap();
            let d = dir.path();
            let stamps = [
                "20261101T030000Z",
                "20261102T030000Z",
                "20261103T030000Z",
                "20261104T030000Z",
            ];
            for st in stamps {
                fs::write(d.join(format!("tapectl-{st}.db")), b"x").unwrap();
            }
            fs::create_dir(d.join("tapectl-20261101T030000Z.keys")).unwrap();
            fs::write(d.join("mine.db"), b"x").unwrap();
            fs::write(d.join("tapectl-notes.db"), b"x").unwrap();
            let written = d.join("tapectl-20261104T030000Z.db");

            let would = prune_backups(d, &written, 2, true).unwrap().removed;
            assert_eq!(
                would,
                [
                    d.join("tapectl-20261102T030000Z.db"),
                    d.join("tapectl-20261101T030000Z.db")
                ]
            );
            assert!(d.join("tapectl-20261101T030000Z.db").exists(), "dry run");

            let removed = prune_backups(d, &written, 2, false).unwrap().removed;
            assert_eq!(removed, would);
            for st in ["20261101T030000Z", "20261102T030000Z"] {
                assert!(!d.join(format!("tapectl-{st}.db")).exists(), "{st}");
            }
            assert!(!d.join("tapectl-20261101T030000Z.keys").exists());
            for kept in [
                "tapectl-20261103T030000Z.db",
                "tapectl-20261104T030000Z.db",
                "mine.db",
                "tapectl-notes.db",
            ] {
                assert!(d.join(kept).exists(), "{kept}");
            }
            // The copy just written is kept even when a later-named one
            // exists (a clock that was ahead): it counts first.
            fs::write(d.join("tapectl-20991231T000000Z.db"), b"x").unwrap();
            let removed = prune_backups(d, &written, 1, false).unwrap().removed;
            assert!(written.exists());
            assert_eq!(
                removed,
                [
                    d.join("tapectl-20991231T000000Z.db"),
                    d.join("tapectl-20261103T030000Z.db")
                ]
            );
        }

        /// Issue #459 item 4: `db backup X` wrote X at the process umask
        /// (0644 under the usual 022), the whole catalog readable by every
        /// local user. The file is created 0600, with the private-key
        /// directory beside it 0700 (it already was: `copy_dir_all`).
        #[test]
        fn a_new_backup_file_is_0600_and_so_is_its_key_directory_0700() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("fresh.db");
            assert!(!dest.exists());

            db_backup(&paths, dest.to_str().unwrap(), true, false)
                .unwrap()
                .copied()
                .expect("a real backup");

            assert_eq!(mode_of(&dest), 0o600);
            assert_eq!(mode_of(&dest.with_extension("keys")), 0o700);
            let siblings: Vec<String> = fs::read_dir(dest_tmp.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                !siblings.iter().any(|n| n.ends_with("-journal")),
                "no journal sidecar is left behind: {siblings:?}"
            );
        }

        /// A dry run copies nothing, so it has no size to report.
        #[test]
        fn a_dry_run_reports_no_copy() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");
            let report = db_backup(&paths, dest.to_str().unwrap(), true, true).unwrap();
            assert!(report.copied().is_none());
            assert!(!dest.exists());
        }

        #[test]
        fn with_include_keys_but_no_keys_dir_present_does_not_error() {
            let tmp = TempDir::new().unwrap();
            let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
            paths.ensure_dirs().unwrap();
            drop(crate::db::open(&paths.db_file).unwrap());
            // keys_dir legitimately doesn't exist — e.g. an operator tenant
            // with keys generated some other way, or a very fresh home.
            fs::remove_dir_all(&paths.keys_dir).unwrap();

            let dest_tmp = TempDir::new().unwrap();
            let dest = dest_tmp.path().join("backup.db");

            let report = db_backup(&paths, dest.to_str().unwrap(), true, false)
                .expect("a missing keys_dir must not turn --include-keys into an error")
                .copied()
                .expect("a real backup reports what it copied");

            assert!(dest.exists());
            assert_eq!(
                report.keys_dir, None,
                "nothing was copied, so no directory to name"
            );
            assert_eq!(report.keys_bytes, 0);
            assert!(!dest.with_extension("keys").exists());
        }

        /// ADR-0012 item 347: the events `db_backup` brought here from
        /// `cli/operations.rs` print the target they always printed. `main`'s
        /// stderr layer and the session-log tee both print an event's target,
        /// so a target that followed the move would change these lines (the
        /// WARN one on stderr at the default level). Each event is driven for
        /// real, under a subscriber built as `main`'s is; the positive control
        /// is an event with no target, which shows this module's own.
        #[test]
        fn the_moved_backup_events_keep_their_operations_rs_target() {
            let (_tmp, paths) = temp_home_with_a_key();
            let dest_tmp = TempDir::new().unwrap();
            let with_keys = dest_tmp.path().join("with-keys.db");
            let without_keys = dest_tmp.path().join("without-keys.db");
            let ((), text) = crate::progress::heard::events_during(
                tracing_subscriber::filter::LevelFilter::DEBUG,
                || {
                    db_backup(&paths, with_keys.to_str().unwrap(), true, false)
                        .unwrap()
                        .copied()
                        .expect("a real backup");
                    db_backup(&paths, without_keys.to_str().unwrap(), false, false)
                        .unwrap()
                        .copied()
                        .expect("a real backup");
                    tracing::warn!("A6-control");
                },
            );
            let line_of = |needle: &str| -> String {
                text.lines()
                    .find(|l| l.contains(needle))
                    .unwrap_or_else(|| panic!("no event says {needle:?}:\n{text}"))
                    .to_string()
            };
            for needle in [
                "private key material copied to backup destination",
                "--include-keys not set; private keys were not copied",
                "database backup complete",
            ] {
                let line = line_of(needle);
                assert!(
                    line.contains(" tapectl::cli::operations: "),
                    "{needle}: printed under another target: {line}"
                );
            }
            let control = line_of("A6-control");
            assert!(
                control.contains(" tapectl::db::maintenance::tests::db_backup_keys: "),
                "positive control: an event with no target prints its module: {control}"
            );
        }
    }

    /// Issue #177: the pre-fix `db_fsck` hand-rolled exactly two orphan
    /// scans (`writes.volume_id`, `stage_slices.stage_set_id`) out of 35
    /// FK edges the schema declares, so a database with orphans anywhere
    /// else reported clean. This fixture orphans four OTHER edges the old
    /// scans never looked at.
    ///
    /// Negative control (pre-fix HEAD): `db_fsck(&conn, false).unwrap()`
    /// returns `issues.is_empty() == true` for this exact fixture.
    #[test]
    fn fsck_reports_orphans_on_edges_the_old_scans_ignored() {
        let conn = crate::db::open_memory().unwrap();

        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();

        // A valid cartridge and location so only the ONE targeted column
        // on each orphan row dangles -- never two edges confused as one.
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
             VALUES ('BC-ORPHAN', 'LTO-6', 2500000000000)",
            [],
        )
        .unwrap();
        let cart_id = conn.last_insert_rowid();

        conn.execute("INSERT INTO locations (name) VALUES ('loc-orphan')", [])
            .unwrap();
        let loc_id = conn.last_insert_rowid();

        // snapshots.unit_id -> units: dangling.
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, source_path)
             VALUES (99999, 1, '/nonexistent')",
            [],
        )
        .unwrap();

        // file_versions.snapshot_id -> snapshots: dangling, on a WITHOUT
        // ROWID table, whose violations `pragma_foreign_key_check` reports
        // with a NULL rowid (migration 030). (This edge was files ->
        // snapshots until 030, and manifest_entries -> manifests until 027
        // dropped both tables, issue #372.)
        conn.execute(
            "INSERT INTO file_versions (snapshot_id, path_id, kind, size_bytes)
             VALUES (99999, 99999, 1, 1)",
            [],
        )
        .unwrap();

        // cartridge_volumes.volume_id -> volumes: dangling.
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, 99999)",
            [cart_id],
        )
        .unwrap();

        // volume_deposits.volume_id -> volumes: dangling.
        conn.execute(
            "INSERT INTO volume_deposits (volume_id, location_id) VALUES (99999, ?1)",
            [loc_id],
        )
        .unwrap();

        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let report = db_fsck(&conn).unwrap();
        assert!(report.integrity_ok);
        assert_eq!(report.repaired, 0, "a dry run must delete nothing");

        let has_edge = |child: &str, parent: &str| {
            report
                .issues
                .iter()
                .any(|i| i.contains(child) && i.contains(parent))
        };
        assert!(
            has_edge("snapshots", "units"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            has_edge("file_versions", "snapshots"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            has_edge("file_versions", "paths"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.contains("file_versions") && i.contains("(by snapshot_id)")),
            "a WITHOUT ROWID table's orphan is named by its key: {:?}",
            report.issues
        );

        // And `--repair` removes it, by its key.
        let repaired = db_fsck_repair(&conn, false, &mut yes).unwrap();
        assert_eq!(repaired.repaired, 4, "the four orphans: {repaired:?}");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM file_versions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "the orphaned file_versions row is deleted");
        assert!(
            db_fsck(&conn).unwrap().issues.is_empty(),
            "clean after the repair"
        );
        assert!(
            has_edge("cartridge_volumes", "volumes"),
            "issues: {:?}",
            report.issues
        );
        assert!(
            has_edge("volume_deposits", "volumes"),
            "issues: {:?}",
            report.issues
        );
    }

    /// Issue #177: `--repair`'s naive DELETEs failed with a bare
    /// `FOREIGN KEY constraint failed` whenever an orphan row had children
    /// of its own -- exactly the shape a real corrupt catalog has, and the
    /// only shape `--repair` exists to fix. This fixture builds a `writes`
    /// row orphaned on `volumes` with a `write_positions` child and a
    /// `verification_results` grandchild (via that child), plus a
    /// `stage_slices` row orphaned on `stage_sets` referenced by a second
    /// `write_positions` row.
    ///
    /// Negative control (pre-fix HEAD): `db_fsck(&conn, true)` returns
    /// `Err` whose text contains `FOREIGN KEY constraint failed`, and every
    /// orphan row is left in place.
    #[test]
    fn fsck_repair_deletes_children_before_parents() {
        let conn = crate::db::open_memory().unwrap();

        conn.execute(
            "INSERT INTO tenants (name, is_operator) VALUES ('t1', 0)",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id) VALUES ('u-1', 'unit1', ?1)",
            [tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, source_path) VALUES (?1, 1, '/src')",
            [unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, slice_size) VALUES (?1, 1048576)",
            [snap_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (?1, 0, 1, 1, 'aa', 'bb')",
            [stage_set_id],
        )
        .unwrap();
        let slice_valid_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
             VALUES ('vol1', 'lto', 'drive0', 1000000, 'sealed')",
            [],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'passed')",
            [volume_id],
        )
        .unwrap();
        let session_id = conn.last_insert_rowid();

        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();

        // An orphan stage_slices row -- its OWN stage_set_id dangles.
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (88888, 0, 1, 1, 'cc', 'dd')",
            [],
        )
        .unwrap();
        let slice_orphan_id = conn.last_insert_rowid();

        // An orphan writes row -- its OWN volume_id dangles.
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, 99999, 'completed')",
            params![stage_set_id, snap_id],
        )
        .unwrap();
        let write_orphan_id = conn.last_insert_rowid();

        // write_positions child of the orphan write, pointing at the VALID
        // slice -- it only dangles once its parent write is deleted.
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position)
             VALUES (?1, ?2, '1')",
            params![write_orphan_id, slice_valid_id],
        )
        .unwrap();
        let wp_child_id = conn.last_insert_rowid();

        // A second write_positions row referencing the orphan slice
        // directly -- it only dangles once the orphan slice is deleted.
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position)
             VALUES (?1, ?2, '2')",
            params![write_orphan_id, slice_orphan_id],
        )
        .unwrap();
        let wp_slice_ref_id = conn.last_insert_rowid();

        // verification_results grandchild of the orphan write, via
        // wp_child -- only dangles once wp_child is deleted.
        conn.execute(
            "INSERT INTO verification_results (session_id, write_position_id, stage_slice_id, result)
             VALUES (?1, ?2, ?3, 'passed')",
            params![session_id, wp_child_id, slice_valid_id],
        )
        .unwrap();
        let vr_id = conn.last_insert_rowid();

        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let report = db_fsck_repair(&conn, false, &mut yes).unwrap();
        assert!(report.integrity_ok);
        assert_eq!(
            report.repaired, 5,
            "must delete write_orphan, slice_orphan, both write_positions \
             rows, and the verification_results row -- report: {report:?}"
        );

        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            remaining, 0,
            "the FK graph must be fully closed after repair"
        );

        for (table, id) in [
            ("writes", write_orphan_id),
            ("stage_slices", slice_orphan_id),
            ("write_positions", wp_child_id),
            ("write_positions", wp_slice_ref_id),
            ("verification_results", vr_id),
        ] {
            let left: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE rowid = {id}"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(left, 0, "{table} rowid {id} should have been deleted");
        }

        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1, "a repair must leave exactly one audit event");
    }

    /// Issue #104: insert orphans into BOTH tables `db_fsck` repairs, then
    /// repair. Three properties at once: `repaired` is a row count (3, not
    /// the old category count of 2), both tables are actually emptied by
    /// the one transaction, and exactly one `events` row records it.
    ///
    /// This is the test that fails against pre-#104 code: it asserted
    /// `repaired == 2` there, and found no event at all.
    ///
    /// Issue #177 strengthens this test's `issues` expectation (2 -> 4):
    /// `pragma_foreign_key_check` reports one line per (child, parent,
    /// constraint) group, and these two `writes` rows dangle on THREE
    /// parents (volumes, stage_sets, snapshots) while the `stage_slices`
    /// row dangles on one (stage_sets) -- four groups, not the old two
    /// hand-kept categories. `repaired == 3` and the single-event
    /// assertion are unchanged.
    #[test]
    fn fsck_repair_is_transactional_row_counted_and_audited() {
        let conn = crate::db::open_memory().unwrap();

        // Two writes and one stage slice, all pointing at ids that do not
        // exist. Deliberately asymmetric so a category count (2) and a row
        // count (3) cannot be confused for each other.
        //
        // `db::open*` sets `PRAGMA foreign_keys = ON`, so orphans of this
        // shape cannot be *created* through tapectl today — they arrive
        // from an older database, a hand-edited one, or a partial restore,
        // which is exactly the population `fsck` exists to serve. The
        // pragma is dropped only to build the fixture, then restored so
        // the repair itself runs under production FK semantics.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        for set_id in [9001, 9002] {
            conn.execute(
                "INSERT INTO writes (volume_id, stage_set_id, snapshot_id, status)
                 VALUES (9999, ?1, 9999, 'completed')",
                params![set_id],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted,
                                       staging_path)
             VALUES (9999, 0, 1, 1, 'aa', 'bb', '/nonexistent/orphan.age')",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        // Without --repair: reported, not touched.
        let dry = db_fsck(&conn).unwrap();
        assert!(dry.integrity_ok, "in-memory db must pass integrity_check");
        assert_eq!(dry.issues.len(), 4, "issues: {:?}", dry.issues);
        assert_eq!(dry.repaired, 0, "a dry run must delete nothing");

        let report = db_fsck_repair(&conn, false, &mut yes).unwrap();
        assert!(report.integrity_ok);
        assert_eq!(
            report.repaired, 3,
            "`repaired` counts deleted rows (2 writes + 1 slice), not the \
             two categories they fall into"
        );

        for table in ["writes", "stage_slices"] {
            let left: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(left, 0, "{table} still holds orphans after repair");
        }

        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1, "a repair must leave exactly one audit event");

        // A repair that finds nothing must not log an event.
        let noop = db_fsck_repair(&conn, false, &mut yes).unwrap();
        assert_eq!(noop.repaired, 0);
        let events_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events_after, 1, "a no-op repair must not log an event");
    }

    /// The clean-database predicate, pinned on its own. A healthy SQLite
    /// database returns exactly one `integrity_check` row reading `ok` —
    /// never zero rows — so `integrity_ok` must not be derived from
    /// emptiness. The genuinely-corrupt multi-row path is NOT covered here:
    /// it needs a real damaged file, which the ungated suite cannot
    /// synthesize portably.
    #[test]
    fn fsck_integrity_ok_on_a_clean_database() {
        let conn = crate::db::open_memory().unwrap();
        let report = db_fsck(&conn).unwrap();
        assert!(report.integrity_ok);
        assert!(report.issues.is_empty(), "issues: {:?}", report.issues);
    }

    /// A catalog at `db_file` that opens but fails SQLite's integrity check,
    /// holding one orphan `units` row (its tenant is gone): two indexes are
    /// given each other's b-tree. Returned on a plain connection, as
    /// `db::open_for_repair` gives `db fsck --repair` one.
    fn damaged_catalog_with_an_orphan(db_file: &Path) -> (Connection, i64) {
        {
            let conn = crate::db::open(db_file).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u-orphan', 'orphan-unit', 99999, 'mtime_size', 1, 'active')",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TABLE zz_a (x); CREATE INDEX zz_ai ON zz_a (x);
                 INSERT INTO zz_a VALUES (1), (2), (3);
                 CREATE TABLE zz_b (y); CREATE INDEX zz_bi ON zz_b (y);
                 INSERT INTO zz_b VALUES ('p'), ('q');",
            )
            .unwrap();
            let root = |name: &str| -> i64 {
                conn.query_row(
                    "SELECT rootpage FROM sqlite_master WHERE name = ?1",
                    [name],
                    |r| r.get(0),
                )
                .unwrap()
            };
            let (a, b) = (root("zz_ai"), root("zz_bi"));
            conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
            conn.execute(
                "UPDATE sqlite_master SET rootpage = ?1 WHERE name = 'zz_ai'",
                [b],
            )
            .unwrap();
            conn.execute(
                "UPDATE sqlite_master SET rootpage = ?1 WHERE name = 'zz_bi'",
                [a],
            )
            .unwrap();
            conn.execute_batch("PRAGMA writable_schema = OFF").unwrap();
        }
        let conn = Connection::open(db_file).unwrap();
        let orphan: i64 = conn
            .query_row("SELECT id FROM units WHERE name = 'orphan-unit'", [], |r| {
                r.get(0)
            })
            .unwrap();
        (conn, orphan)
    }

    /// Issue #530 (ADR-0012 item 249): `db fsck --repair` refuses on a
    /// catalog that fails SQLite's integrity check, its dry run too, and
    /// deletes nothing: the orphan it reports is still there, and no repair
    /// event is written. A plain `db fsck` still reports both findings. On
    /// the parent the repair ran and deleted the orphan.
    #[test]
    fn fsck_repair_refuses_on_a_failed_integrity_check() {
        let tmp = TempDir::new().unwrap();
        let (conn, orphan) = damaged_catalog_with_an_orphan(&tmp.path().join("tapectl.db"));

        let report = db_fsck(&conn).unwrap();
        assert!(
            !report.integrity_ok,
            "the fixture must fail the integrity check"
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.starts_with("foreign_key_check: 1 row in units")),
            "{:?}",
            report.issues
        );

        for dry_run in [false, true] {
            let err =
                db_fsck_repair(&conn, dry_run, &mut yes).expect_err("a repair must be refused");
            let msg = err.to_string();
            assert!(
                msg.contains("db fsck --repair refuses")
                    && msg.contains("fails SQLite's integrity check")
                    && msg.contains("Nothing was deleted")
                    && msg.contains("foreign_key_check: 1 row in units"),
                "dry_run={dry_run}: {msg}"
            );
            crate::cli::remedy_commands::assert_names_parsing_commands(
                &msg,
                &[("<backup>", "/b/t.db")],
                &["tapectl db import /b/t.db", "tapectl db fsck"],
            );
        }
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM units WHERE id = ?1",
                params![orphan],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "a refused repair deletes nothing");
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 0);
    }

    /// Issue #530: what a repair deleted can be identified afterwards. The
    /// report and the `db_fsck_repair` event name each row (the parent's
    /// event held per-table counts only), a WITHOUT ROWID table's by its
    /// key.
    #[test]
    fn fsck_repair_names_each_row_it_deleted() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        for set_id in [9001, 9002] {
            conn.execute(
                "INSERT INTO writes (volume_id, stage_set_id, snapshot_id, status)
                 VALUES (9999, ?1, 9999, 'completed')",
                params![set_id],
            )
            .unwrap();
        }
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM writes ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let report = db_fsck_repair(&conn, false, &mut yes).unwrap();
        let mut deleted = report.deleted.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            ids.iter()
                .map(|id| format!("writes rowid {id}"))
                .collect::<Vec<_>>()
        );
        let detail: String = conn
            .query_row(
                "SELECT details FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for id in &ids {
            assert!(
                detail.contains(&format!("writes rowid {id}")),
                "the event names each deleted row: {detail}"
            );
        }
    }

    /// Item 357 (Q83): rows a delete's cascade removed are reported by the
    /// event too. An orphan `stage_sets` row takes its `stage_ids` rows with
    /// it; the event names the two, not only the one.
    #[test]
    fn fsck_repair_event_counts_cascaded_rows() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "INSERT INTO stage_sets (id, snapshot_id, slice_size) VALUES (9001, 9999, 1024)",
            [],
        )
        .unwrap();
        for id in [1, 2] {
            conn.execute(
                "INSERT INTO stage_ids (stage_set_id, kind, id) VALUES (9001, 'u', ?1)",
                params![id],
            )
            .unwrap();
        }
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let report = db_fsck_repair(&conn, false, &mut yes).unwrap();
        assert_eq!(report.deleted, vec!["stage_sets rowid 9001".to_string()]);
        let detail: String = conn
            .query_row(
                "SELECT details FROM events WHERE action = 'db_fsck_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            detail.contains("cascades removed or changed 2 more rows"),
            "{detail}"
        );
        let ids: i64 = conn
            .query_row("SELECT COUNT(*) FROM stage_ids", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ids, 0, "premise: the cascade took the children");
    }

    /// A file-backed catalog at `db_file` holding two `writes` rows whose
    /// parents do not exist, for the busy tests below (the orphans of
    /// [`fsck_repair_is_transactional_row_counted_and_audited`]).
    fn file_catalog_with_orphans(db_file: &Path) -> Connection {
        let conn = crate::db::open(db_file).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        for set_id in [9001, 9002] {
            conn.execute(
                "INSERT INTO writes (volume_id, stage_set_id, snapshot_id, status)
                 VALUES (9999, ?1, 9999, 'completed')",
                params![set_id],
            )
            .unwrap();
        }
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn
    }

    /// Another connection to `db_file` takes the write lock, writes, and
    /// holds it for `hold` before it commits; returns once the lock is held.
    fn hold_the_write_lock(
        db_file: &Path,
        hold: std::time::Duration,
    ) -> std::thread::JoinHandle<()> {
        let path = db_file.to_path_buf();
        let (ready, held) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("BEGIN IMMEDIATE").unwrap();
            c.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('holder', 0, 'active')",
                [],
            )
            .unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(hold);
            c.execute_batch("COMMIT").unwrap();
        });
        held.recv().unwrap();
        holder
    }

    /// Finding T6, busy.rs rule 2: the repair reads `pragma_foreign_key_check`
    /// and then deletes, so it starts IMMEDIATE. A DEFERRED one read under a
    /// snapshot, and the first DELETE failed at once (`SQLITE_BUSY_SNAPSHOT`,
    /// or busy with the writer still in) when another process wrote in
    /// between, with no `busy_timeout` wait. Here another connection holds
    /// the write lock for 300 ms, well inside the 5 s `busy_timeout`: the
    /// repair waits for it and runs.
    #[test]
    fn fsck_repair_waits_out_a_writer_instead_of_failing_busy() {
        let tmp = TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = file_catalog_with_orphans(&db_file);
        let holder = hold_the_write_lock(&db_file, std::time::Duration::from_millis(300));
        let report = db_fsck_repair(&conn, false, &mut yes);
        holder.join().unwrap();
        let report = report.expect("the repair waits for the lock, then runs");
        assert_eq!(report.repaired, 2, "both orphans deleted");
        let tenants: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tenants WHERE name = 'holder'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tenants, 1, "the other writer's row landed too");
    }

    /// Finding T6, busy.rs rule 4: a repair that cannot get the write lock
    /// within `busy_timeout` fails as a busy catalog, which `main` exits 75
    /// for ("run it again"), never as a plain error (2). The pre-repair
    /// findings stay in its text (issue #177).
    #[test]
    fn fsck_repair_that_cannot_get_the_lock_is_a_busy_catalog() {
        let tmp = TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = file_catalog_with_orphans(&db_file);
        conn.pragma_update(None, "busy_timeout", 50).unwrap();
        let holder = hold_the_write_lock(&db_file, std::time::Duration::from_millis(1500));
        let err = db_fsck_repair(&conn, false, &mut yes).expect_err("the lock is held throughout");
        holder.join().unwrap();
        let msg = err.to_string();
        assert!(
            crate::db::busy::is_catalog_busy(&anyhow::Error::from(err)),
            "a busy repair is a busy catalog (exit 75): {msg}"
        );
        assert!(
            msg.contains("pre-repair issues") && msg.contains("writes"),
            "the pre-repair findings are named: {msg}"
        );
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 2, "nothing was deleted");
    }

    /// A catalog in a file with the unit `photos` and three paths in its
    /// search index.
    fn indexed_catalog(dir: &TempDir) -> std::path::PathBuf {
        let path = dir.path().join("tapectl.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name) VALUES (1, 'acme');
             INSERT INTO units (id, uuid, name, tenant_id) VALUES (1, 'u-1', 'photos', 1);
             INSERT INTO paths (unit_id, path) VALUES (1, 'a/cat.jpg'), (1, 'a/dog.jpg'),
                                                      (1, 'b/bird.jpg');",
        )
        .unwrap();
        path
    }

    fn found_by_search(conn: &Connection, word: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM paths_fts WHERE paths_fts MATCH ?1",
            [word],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// The search index emptied, wrong in one word with the right count, and
    /// damaged in itself: each is one finding in the operator's words, no
    /// integrity failure, and mended by `--repair`, which deletes nothing.
    #[test]
    fn fsck_finds_an_emptied_search_index() {
        for (spoil, indexed) in [
            ("INSERT INTO paths_fts(paths_fts) VALUES('delete-all')", 0),
            (
                "INSERT INTO paths_fts(paths_fts, rowid, path) VALUES('delete', 1, 'a/cat.jpg');
                 INSERT INTO paths_fts(rowid, path) VALUES (1, 'a/cow.jpg')",
                3,
            ),
            (
                "DELETE FROM paths_fts_idx; DELETE FROM paths_fts_data WHERE id > 10",
                3,
            ),
        ] {
            let dir = TempDir::new().unwrap();
            let conn = crate::db::open(&indexed_catalog(&dir)).unwrap();
            assert!(db_fsck(&conn).unwrap().issues.is_empty());
            conn.execute_batch(spoil).unwrap();

            let report = db_fsck(&conn).unwrap();
            assert!(report.integrity_ok, "{spoil}: {:?}", report.issues);
            assert_eq!(
                report.issues,
                vec![format!(
                    "the file search index does not match the catalog's paths (3 paths, {indexed} \
                     indexed): searches miss files. `tapectl db fsck --repair` rebuilds it; \
                     nothing is lost"
                )],
                "{spoil}"
            );

            let previewed = db_fsck_repair(&conn, true, &mut yes).unwrap();
            assert_eq!(
                previewed.issues.len(),
                1,
                "{spoil}: a dry run mends nothing"
            );
            let repaired = db_fsck_repair(&conn, false, &mut yes).unwrap();
            assert_eq!(
                (repaired.repaired, repaired.deleted.len()),
                (0, 0),
                "{spoil}"
            );
            assert!(repaired.notes.iter().any(|n| n.contains("was rebuilt")));
            assert!(db_fsck(&conn).unwrap().issues.is_empty());
            assert_eq!(found_by_search(&conn, "cat"), 1, "{spoil}");
            let events: Vec<String> = conn
                .prepare("SELECT details FROM events WHERE action = 'db_fsck_repair'")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();
            assert_eq!(events.len(), 1, "{spoil}: {events:?}");
            assert!(
                events[0].contains("rebuilt the file search index"),
                "{events:?}"
            );
        }
    }

    /// FTS5 and SQLite both say "malformed" of an index that can be made
    /// again: nothing that reaches the operator does.
    #[test]
    fn the_word_malformed_never_reaches_the_operator() {
        let dir = TempDir::new().unwrap();
        let conn = crate::db::open(&indexed_catalog(&dir)).unwrap();
        conn.execute_batch("DELETE FROM paths_fts_idx; DELETE FROM paths_fts_data WHERE id > 10")
            .unwrap();
        // The control: SQLite itself says it, or "corruption", of the index.
        let raw: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert!(
            raw.contains("malformed") || raw.contains("corruption"),
            "{raw}"
        );
        // A copy of it is whole but for the index, and goes back in: an
        // older one in its place would lose records for nothing.
        let copy = dir.path().join("copy.db");
        conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
        assert_eq!(backup_check_failure(&copy), None);
        assert!(crate::db::check_import_source(&copy).is_ok());
        for report in [
            db_fsck(&conn).unwrap(),
            db_fsck_repair(&conn, true, &mut yes).unwrap(),
            db_fsck_repair(&conn, false, &mut yes).unwrap(),
        ] {
            assert!(!report.issues.is_empty());
            for line in report.issues.iter().chain(&report.notes) {
                assert!(!line.contains("malformed"), "{line}");
                assert!(!line.contains("corruption"), "{line}");
            }
        }
    }

    /// Beside a command that is writing, the full comparison is left out and
    /// said so, at once; the counts are compared all the same.
    #[test]
    fn fsck_beside_a_writer_does_not_wait() {
        let dir = TempDir::new().unwrap();
        let path = indexed_catalog(&dir);
        let conn = crate::db::open(&path).unwrap();
        let writer = crate::db::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        let report = db_fsck(&conn).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        assert_eq!(
            report.notes,
            vec!["search index: not checked in full, the catalog is busy"]
        );
        writer.execute_batch("ROLLBACK").unwrap();
        let wait: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(wait, 5000, "the connection waits for a lock again");
        conn.execute_batch("INSERT INTO paths_fts(paths_fts) VALUES('delete-all')")
            .unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let report = db_fsck(&conn).unwrap();
        assert_eq!(report.issues.len(), 1, "{:?}", report.issues);
        writer.execute_batch("ROLLBACK").unwrap();
    }

    /// A contradiction is a finding with its way on, exit 1, and nothing
    /// `--repair` touches.
    #[test]
    fn fsck_names_a_contradiction_and_repair_leaves_it() {
        let dir = TempDir::new().unwrap();
        let conn = crate::db::open(&indexed_catalog(&dir)).unwrap();
        conn.execute("UPDATE units SET encrypt = 5", []).unwrap();
        // Nothing is deleted, so nothing is asked.
        for report in [
            db_fsck(&conn).unwrap(),
            db_fsck_repair(&conn, false, &mut not_given).unwrap(),
        ] {
            assert!(report.integrity_ok);
            assert_eq!(
                report.issues,
                vec!["unit photos has a yes-or-no value that is neither: encrypt is 5"]
            );
            assert_eq!(report.notes, vec![invariants::WAY_ON]);
            assert_eq!(crate::cli::db::fsck_exit_code(&report), 1);
        }
    }

    /// `db import` asks the same of the backup, before it replaces anything:
    /// each fault is a fact in the question, and is said again once the
    /// backup is the catalog. None refuses it. A backup of schema 1, which
    /// has no table of marks, is asked what it can be.
    #[test]
    fn import_shows_what_fsck_would_find_in_the_backup() {
        for schema_1 in [false, true] {
            let src = TempDir::new().unwrap();
            let path = src.path().join("old.db");
            let conn = if schema_1 {
                let mut conn = Connection::open(&path).unwrap();
                crate::db::migrate_to(&mut conn, Some(1)).unwrap();
                conn
            } else {
                crate::db::open(&path).unwrap()
            };
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO tenants (id, name) VALUES (1, 'acme');
                 INSERT INTO units (id, uuid, name, tenant_id, encrypt)
                     VALUES (1, 'u-1', 'photos', 1, 5);
                 INSERT INTO paths (unit_id, path) VALUES (1, 'a.jpg');
                 INSERT INTO paths_fts(paths_fts) VALUES('delete-all');
                 INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (7, 8);",
            )
            .unwrap();
            drop(conn);
            let home = TempDir::new().unwrap();
            let paths = crate::config::TapectlPaths::new(home.path().to_path_buf());
            let source = path.to_str().unwrap();
            let expected = [
                "1 row in cartridge_volumes references missing volumes",
                "the file search index does not match",
                "unit photos has a yes-or-no value that is neither",
            ];
            let Import::Previewed { faults, .. } =
                db_import(&paths, source, true, &mut yes).unwrap()
            else {
                panic!("a dry run");
            };
            for what in expected {
                assert!(
                    faults.iter().any(|f| f.contains(what)),
                    "{what}: {faults:?}"
                );
            }
            let mut asked = Vec::new();
            let mut consent = |_: &str, facts: &[String]| -> Result<()> {
                asked = facts.to_vec();
                Ok(())
            };
            let Import::Imported { faults, .. } =
                db_import(&paths, source, false, &mut consent).unwrap()
            else {
                panic!("an import");
            };
            let lines = db_import_fault_lines(&faults);
            for what in expected {
                assert!(
                    asked
                        .iter()
                        .any(|f| f.contains("has a fault `tapectl db fsck` names")
                            && f.contains(what)),
                    "{what}: {asked:?}"
                );
                assert!(lines.iter().any(|l| l.contains(what)), "{what}: {lines:?}");
            }
            assert!(db_import_fault_lines(&[]).is_empty());
        }
    }

    /// C-1: a lost host. The catalog comes back from its backup and the key
    /// files do not, or the new home's own files stand under their names: the
    /// import says so as it closes, and refuses for none of it.
    #[test]
    fn an_import_names_the_keys_that_did_not_come_back() {
        let home = |dir: &TempDir| {
            let paths = crate::config::TapectlPaths::new(dir.path().join("home"));
            paths.ensure_dirs().unwrap();
            paths
        };
        let (lost, new) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let old = home(&lost);
        let conn = crate::db::open(&old.db_file).unwrap();
        crate::tenant::add_tenant(&conn, &old, "op", None, true).unwrap();
        drop(conn);
        let source = old.db_file.to_str().unwrap();

        let paths = home(&new);
        let minted = crate::db::open(&paths.db_file).unwrap();
        crate::tenant::add_tenant(&minted, &paths, "op", None, true).unwrap();
        drop(minted);
        let (_, backup) = crate::crypto::keys::key_paths(&paths.keys_dir, "op", "backup");
        fs::remove_file(&backup).unwrap();

        let Import::Imported { keys, .. } = db_import(&paths, source, false, &mut yes).unwrap()
        else {
            panic!("an import");
        };
        let said: Vec<_> = keys.iter().map(|k| (k.alias.as_str(), k.wrong)).collect();
        assert_eq!(said, [("op-backup", false), ("op-primary", true)]);
        let lines = db_import_key_lines(&paths, &keys);
        assert!(lines[0].contains("`tapectl audit`"), "{lines:?}");
        assert!(lines[1].contains("is not on this host"), "{lines:?}");
        assert!(
            lines[2].contains("keys/op-primary.age.key is not the key"),
            "{lines:?}"
        );

        // With the keys back, nothing. (Another home: an import a second
        // would meet the catalog the first one kept.)
        let new = TempDir::new().unwrap();
        let paths = home(&new);
        for entry in fs::read_dir(&old.keys_dir).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), paths.keys_dir.join(entry.file_name())).unwrap();
        }
        let Import::Imported { keys, .. } = db_import(&paths, source, false, &mut yes).unwrap()
        else {
            panic!("an import");
        };
        assert!(db_import_key_lines(&paths, &keys).is_empty(), "{keys:?}");
    }

    /// `photos` v1 and v2 on the sealed volume V1, one slice each at two tape
    /// positions; then v2's staging row is gone, as a partial restore leaves
    /// it: its write, its slice and its file table have no parent.
    fn a_lost_staging(dir: &TempDir) -> Connection {
        let conn = crate::db::open(&indexed_catalog(dir)).unwrap();
        conn.execute_batch(
            "INSERT INTO snapshots (id, unit_id, version, source_path, status)
                 VALUES (1, 1, 1, '/p', 'current'), (2, 1, 2, '/p', 'current');
             INSERT INTO stage_sets (id, snapshot_id, slice_size) VALUES (1, 1, 512), (2, 2, 512);
             INSERT INTO stage_slices (id, stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted)
                 VALUES (1, 1, 1, 10, 20, 'a', 'b'), (2, 2, 1, 10, 20, 'c', 'd');
             INSERT INTO stage_ids (stage_set_id, kind, id) VALUES (2, 'u', 1000), (2, 'g', 1000);
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (1, 'V1', 'lto', 'l', 1000, 'sealed'), (2, 'V2', 'lto', 'l', 1000, 'sealed');
             INSERT INTO writes (id, stage_set_id, snapshot_id, volume_id, status)
                 VALUES (1, 1, 1, 1, 'completed'), (2, 2, 2, 1, 'completed');
             INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                 VALUES (1, 1, '5', 'written'), (2, 2, '6', 'written');
             PRAGMA foreign_keys = OFF;
             DELETE FROM stage_sets WHERE id = 2;
             PRAGMA foreign_keys = ON;",
        )
        .unwrap();
        conn
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    /// The repair asks before it deletes, once, and a No (or nobody there to
    /// answer) leaves every row, with the findings for `--json`. A dry run
    /// has the same list and asks nothing.
    #[test]
    fn repair_asks_before_it_deletes() {
        let dir = TempDir::new().unwrap();
        let conn = a_lost_staging(&dir);
        let rows = orphans::tally(&conn).unwrap();
        let mut never = |_: &str, _: &[String]| -> Result<()> { panic!("a dry run asks nothing") };
        let shown = db_fsck_repair(&conn, true, &mut never).unwrap();
        assert!(shown.dry_run && shown.deleted.is_empty() && shown.repaired == 0);
        assert_eq!(
            orphans::tally(&conn).unwrap(),
            rows,
            "a dry run deletes nothing"
        );

        let mut asked = Vec::new();
        let mut no = |action: &str, facts: &[String]| -> Result<()> {
            asked.push((action.to_string(), facts.to_vec()));
            not_given(action, facts)
        };
        let err = db_fsck_repair(&conn, false, &mut no).expect_err("not confirmed");
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, "delete 5 rows from the catalog");
        assert_eq!(asked[0].1[..shown.described.len()], shown.described[..]);
        let said = err.to_string();
        assert!(said.contains("Nothing was changed."), "{said}");
        let TapectlError::WithJson { payload, .. } = &err else {
            panic!("the findings go with it: {err:?}");
        };
        assert_eq!(payload["refused"], true);
        assert_eq!(payload["repaired"], 0);
        assert!(payload["issues"].as_array().is_some_and(|i| !i.is_empty()));
        assert_eq!(orphans::tally(&conn).unwrap(), rows, "a No deletes nothing");

        let done = db_fsck_repair(&conn, false, &mut yes).unwrap();
        assert_eq!(done.described, shown.described);
        assert!(db_fsck(&conn).unwrap().issues.is_empty());
    }

    /// What is asked about is in the catalog's words: the volume and the
    /// version a record was of, the rest counted by kind, and what goes with
    /// them.
    #[test]
    fn repair_names_the_volume_and_the_unit() {
        let dir = TempDir::new().unwrap();
        let conn = a_lost_staging(&dir);
        let mut described = db_fsck_repair(&conn, true, &mut yes).unwrap().described;
        described.sort();
        assert_eq!(
            described,
            vec![
                "1 slice record, whose staging's row is gone",
                "2 id-map records, whose staging's row is gone",
                "and 1 row that hangs from these: 1 tape position",
                "the record that volume V1 holds photos v2 (its staging's row is gone)",
            ]
        );
        // With the volume's own row gone there is no label to say.
        let dir = TempDir::new().unwrap();
        let conn = a_lost_staging(&dir);
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF; DELETE FROM volumes WHERE id = 1; PRAGMA foreign_keys = ON",
        )
        .unwrap();
        let described = db_fsck_repair(&conn, true, &mut yes).unwrap().described;
        assert!(
            described.contains(&"writes row 1, whose volumes row 1 is missing".to_string()),
            "{described:?}"
        );
    }

    /// After it, the way back for each volume that lost some of its record,
    /// and for no other: a volume given up, or one that lost nothing.
    #[test]
    fn repair_names_the_rebuild() {
        for given_up in [false, true] {
            let dir = TempDir::new().unwrap();
            let conn = a_lost_staging(&dir);
            if given_up {
                conn.execute("UPDATE volumes SET status = 'retired' WHERE id = 1", [])
                    .unwrap();
            }
            let report = db_fsck_repair(&conn, false, &mut yes).unwrap();
            let expected: Vec<String> = match given_up {
                true => vec![],
                false => vec![
                    "volume V1 lost records: `tapectl catalog rebuild --from-volume --device \
                     <DEVICE> --key <KEY>` puts back what its tape holds"
                        .into(),
                ],
            };
            assert_eq!(report.notes, expected);
        }
        // A volume whose own row goes (its location is gone).
        let dir = TempDir::new().unwrap();
        let conn = a_lost_staging(&dir);
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF; UPDATE volumes SET location_id = 77 WHERE id = 2;
             PRAGMA foreign_keys = ON",
        )
        .unwrap();
        let report = db_fsck_repair(&conn, false, &mut yes).unwrap();
        assert!(
            report
                .described
                .contains(&"volume V2 itself (its location's row is gone)".into()),
            "{:?}",
            report.described
        );
        assert!(
            report.notes[1].starts_with("volume V2 is no longer in the catalog: "),
            "{:?}",
            report.notes
        );
    }

    /// What is deleted is what was shown: the catalog changing while the
    /// question waits is a refusal, and nothing is deleted.
    #[test]
    fn repair_commits_only_the_list_it_showed() {
        let dir = TempDir::new().unwrap();
        let conn = a_lost_staging(&dir);
        let other = Connection::open(dir.path().join("tapectl.db")).unwrap();
        let mut meanwhile = |_: &str, _: &[String]| -> Result<()> {
            other
                .execute_batch(
                    "PRAGMA foreign_keys = OFF;
                     INSERT INTO volume_deposits (volume_id, location_id) VALUES (1, 88);",
                )
                .unwrap();
            Ok(())
        };
        let writes = count(&conn, "writes");
        let err = db_fsck_repair(&conn, false, &mut meanwhile).expect_err("another list");
        assert!(
            err.to_string()
                .contains("the catalog changed while you read: run it again"),
            "{err}"
        );
        assert_eq!(count(&conn, "writes"), writes);
        assert_eq!(count(&conn, "volume_deposits"), 1);
        assert_eq!(
            db_fsck_repair(&conn, false, &mut yes).unwrap().repaired,
            6,
            "run again, it is asked about and deleted"
        );
    }

    /// The index is mended whatever the answer, and a refusal says that it
    /// was; the list is made although deleting a path from an index that
    /// never had it is an error.
    #[test]
    fn a_refused_repair_says_that_the_index_was_rebuilt() {
        let dir = TempDir::new().unwrap();
        let conn = a_lost_staging(&dir);
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO paths (id, unit_id, path) VALUES (99, 55, 'nobody/s.jpg');
             PRAGMA foreign_keys = ON;
             INSERT INTO paths_fts(paths_fts) VALUES('delete-all');",
        )
        .unwrap();
        let dry = db_fsck_repair(&conn, true, &mut yes).unwrap();
        assert!(
            dry.described
                .contains(&"1 path, whose unit's row is gone".to_string()),
            "{:?}",
            dry.described
        );
        assert_eq!(db_fsck(&conn).unwrap().issues, dry.issues, "nothing mended");
        let err = db_fsck_repair(&conn, false, &mut not_given).expect_err("not confirmed");
        assert!(
            err.to_string()
                .contains("The file search index was rebuilt before this was asked"),
            "{err}"
        );
        assert_eq!(found_by_search(&conn, "bird"), 1);
        assert_eq!(count(&conn, "writes"), 2, "no row was deleted");
    }
}
