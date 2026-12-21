//! Pending/dirty detection (`docs/design/v2-open-questions.md` §11):
//! "units with no snapshot, or whose latest snapshot's walk fingerprint
//! (checksum_mode, default mtime_size) differs."
//!
//! The fingerprint is deliberately the same shape `staging::snapshot_create`
//! already records for each version (path, size_bytes, mtime) —
//! comparing a fresh walk against that recorded set needs no new schema and
//! stays consistent with what a real `snapshot create` would see. Media
//! immutability (§11: "pending ≈ new folders in practice") means the common
//! case is "no snapshot at all," which classifies without needing the
//! comparison; `mtime_size` is the documented default and stays exactly
//! that fast, no-hashing comparison unconditionally.
//!
//! Issue #36/H10 wires up the other two `checksum_mode` values on top of
//! that same comparison, never replacing it: `sha256` additionally compares
//! content hash for regular files once the mtime_size fingerprint already
//! matches — the one edit mtime_size can never catch (same path, size,
//! mtime, different bytes). `sha256_on_archive` means "hash at archive
//! time," so dirty detection for it is deliberately identical to
//! `mtime_size` (coordinator decision, issue #36). This makes `classify`
//! the single scanner every caller (`unit info --dirty`, `mark-tape-
//! only`'s guard, `report dirty`, and the pre-existing `collection
//! sync/status/plan`) shares — a second, independently-written dirty check
//! is exactly the class of bug issue #33 spent a cycle fixing (a walk and a
//! validator disagreeing about the same fact).
//!
//! The actual comparison — "does this walk match snapshot N, by
//! checksum_mode" — lives in `crate::unit::content_match` (issue #159):
//! that's the pure half `staging::snapshot_create` also needs, to decide
//! whether minting a new version is even necessary, without this module
//! having to expose its own directory walk to a caller in a lower module
//! (`staging` cannot depend on `collection`; see that module's doc comment
//! for the dependency-direction reasoning). `classify` here stays the
//! "walk, then compare" convenience wrapper every *Dirty* caller uses.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rusqlite::Connection;
use walkdir::WalkDir;

use crate::config::CollectionConfig;
use crate::db::models::Unit;
use crate::error::{Result, TapectlError};
use crate::unit::content_match::{self, FileStamp};

pub use crate::unit::content_match::FingerprintDiff;

/// Why a unit is pending (CONTEXT.md: Pending is either form).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingReason {
    /// No snapshot exists at all — Never Archived.
    New,
    /// A snapshot exists, but the current on-disk fingerprint no longer
    /// matches its recorded one (files added/removed/changed).
    Dirty,
    /// The newest snapshot matches the source but was never staged: it is
    /// `created`, so no stage set holds it and no tape does (ADR-0012 item
    /// 247, #529). Pending in its own right: the content that exists now is
    /// on no tape, whatever older version a tape holds.
    Unstaged,
}

// `FingerprintDiff` itself (specific added/removed/modified paths behind a
// `Dirty` verdict) now lives in `crate::unit::content_match`, re-exported
// above — its definition doesn't belong to this module any more than the
// comparison that produces it does.

/// A unit needing archival work, with an on-disk size estimate (fresh walk,
/// plaintext bytes — the same figure `snapshot_create` would record). This
/// is a planning estimate, not a commitment: the real capacity gate is
/// `Layout::validate` at actual write time.
#[derive(Debug, Clone)]
pub struct PendingUnit {
    pub unit: Unit,
    pub reason: PendingReason,
    pub estimated_bytes: u64,
    /// Specific added/removed/modified paths — see `FingerprintDiff`.
    pub changes: FingerprintDiff,
}

/// One unit refused during a collection-wide scan
/// (`pending_units_for_collection`) because its OWN `.tapectl-unit.toml`
/// could not be parsed — ADR-0012's 2026-09-22 amendment (issue #285): "an
/// unparseable unit dotfile refuses that unit, not the collection." A parse
/// failure in one unit's dotfile is evidence about that unit's file alone;
/// it never generalises to any other unit under the same collection root.
/// The unit is excluded from [`PendingScan::pending`] and named here
/// instead — never archived, and never best-effort archived with its
/// (possibly load-bearing, unreadable) `[excludes]` section silently
/// dropped.
#[derive(Debug, Clone)]
pub struct RefusedUnit {
    /// The unit's registered name (`units.name`), for an operator to find it.
    pub unit_name: String,
    /// The dotfile's own path (`<unit_path>/.tapectl-unit.toml`), named
    /// explicitly rather than left only inside `reason`'s free-text message
    /// so a `--json` caller can act on it without parsing prose.
    pub path: String,
    /// The walk's error text: `read_dotfile`'s, already path-and-key-qualified
    /// (issue #285, `unit::dotfile::read_dotfile`), or "unreadable: ..." naming
    /// what the walk could not read (item 358, Q88; `path` is then still the
    /// dotfile's).
    pub reason: String,
}

/// The result of scanning one collection for archival work (issue #285):
/// units ready to archive, and units refused because their own dotfile
/// could not be parsed or the walk of their directory could not read
/// something (item 358, Q88). Every caller of `pending_units_for_collection`
/// (`collection sync|status|plan|run`) must report `refused` and exit
/// non-zero when it is non-empty — silently proceeding as though the
/// collection were fully healthy is exactly the failure this type exists to
/// make impossible to forget.
#[derive(Debug, Clone, Default)]
pub struct PendingScan {
    pub pending: Vec<PendingUnit>,
    pub refused: Vec<RefusedUnit>,
}

/// Fresh walk of `unit_path`, sorted by path. Mirrors
/// `staging::walk_directory`'s file enumeration and its exact
/// whole-second mtime conversion, so a byte-identical directory always
/// produces a byte-identical fingerprint against a byte-identical
/// snapshot.
///
/// **Issue #49:** this walk used to be deliberately unfiltered, on the
/// reasoning that "excludes are a tar-time / archive-content concern
/// applied later at stage create, and the `files` table this compares
/// against is unfiltered too." That stopped being true once #49 wired
/// `staging::walk_directory` (which populates `files`) through the shared
/// `staging::exclude` matcher — an unfiltered `walk_fingerprint` compared
/// against a now-FILTERED `files` table would report every excluded file
/// as a permanent phantom `added` entry (exactly the trap #49's own design
/// review flagged: worse than the bug being fixed). So this walk applies
/// the identical matcher, via `exclude::effective_compiled` — the same
/// combination of `global_excludes` (`config.defaults.global_excludes`,
/// passed in by the caller) and this directory's own dotfile patterns
/// (read internally, keyed off `unit_path`) that `staging::walk_directory`
/// uses — same predicate, same source, same combination logic, so the two
/// walks cannot independently disagree about the same fact (issues
/// #33/#36/#48's shared failure shape).
///
/// It fails on a dotfile that cannot be parsed and on a directory or entry
/// the walk cannot read (item 358, Q88); never by dropping what it could not
/// see.
pub(super) fn walk_fingerprint(
    unit_path: &Path,
    global_excludes: &[String],
) -> Result<Vec<FileStamp>> {
    let exclude_compiled = crate::staging::exclude::effective_compiled(unit_path, global_excludes)?;
    let mut out = Vec::new();
    // The same pruning as `walk_directory`: nothing inside a pruned subtree
    // is descended, so what cannot be read there fails neither walk.
    let walker = WalkDir::new(unit_path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            !(e.file_type().is_dir() && exclude_compiled.excludes_dir_entry(e.path()))
        });
    for entry in walker {
        // A walk or metadata error is the unit's, not a missing file's: it is
        // returned, as `staging::walk_directory` returns it, so the caller
        // reports the unit unreadable and not its files removed (ADR-0012
        // item 358, Q88).
        let entry = entry.map_err(|e| TapectlError::Other(format!("unreadable: {e}")))?;
        let path = entry.path();
        if path == unit_path {
            continue; // skip root, same as walk_directory
        }
        let meta = entry
            .metadata()
            .map_err(|e| TapectlError::Other(format!("unreadable: {}: {e}", path.display())))?;
        // Review 15 Q19 (B6-2, ADR-0012 item 365): a folder is content, by
        // its path alone, as `snapshot create` compares it; a folder a
        // directory pattern prunes is listed (it is recorded, empty) and
        // nothing below it.
        if meta.is_dir() {
            out.push(FileStamp::folder(
                crate::volume::index::escape_os(
                    path.strip_prefix(unit_path).unwrap_or(path).as_os_str(),
                )
                .into_owned(),
            ));
            continue;
        }
        // Issue #49: identical predicate to walk_directory's — see the
        // module-level doc comment above and `exclude::is_excluded`'s own
        // doc comment for why directories (already filtered out above)
        // are never tested here either.
        if crate::staging::exclude::is_excluded(path, &exclude_compiled) {
            continue;
        }
        // The relative path is a name's bytes, written in the escaped form
        // of `volume-format-v3.md` §1.5 (ADR-0012 item 297, #569) that
        // `staging::walk_directory` records in the catalog, so the two walks
        // spell every name alike (a name that is not UTF-8, or has a
        // backslash, included). Nothing here converts a name lossily.
        let rel = crate::volume::index::escape_os(
            path.strip_prefix(unit_path).unwrap_or(path).as_os_str(),
        )
        .into_owned();
        out.push(FileStamp {
            path: rel,
            size_bytes: meta.len() as i64,
            mtime_ns: crate::db::files::mtime_ns_from_secs(meta.mtime()),
        });
    }
    out.sort();
    Ok(out)
}

/// Whether the unit's directory is there. `try_exists`, not `is_dir`: EACCES,
/// EIO or ESTALE on the look is an unreadable unit, never a vanished or clean
/// one (item 105's rule, as item 358 Q89 applied it to the dotfile).
pub(crate) fn unit_dir_present(unit_path: &Path) -> Result<bool> {
    match unit_path.try_exists() {
        Ok(there) => Ok(there && unit_path.is_dir()),
        Err(e) => Err(TapectlError::Other(format!(
            "unreadable: cannot look for the unit directory {} ({e})",
            unit_path.display()
        ))),
    }
}

/// Classify one unit: `None` if it has a snapshot whose recorded content
/// matches the current directory (not pending); `Some` otherwise, naming
/// why, estimating its current size from the same walk (one filesystem
/// pass either way), and — when dirty — the specific added/removed/
/// modified paths (issue #36/H10).
///
/// The comparison itself — including how `unit.checksum_mode` decides its
/// thoroughness — is `unit::content_match::matches_snapshot` (issue #159):
/// this function's whole job is "walk, then compare," the convenience half
/// of that split. `global_excludes` is `config.defaults.global_excludes`
/// (issue #49) — passed through to `walk_fingerprint` so this scan can
/// never disagree with `staging::walk_directory`/`snapshot_create` about
/// which files are part of the unit's tracked content.
pub fn classify(
    conn: &Connection,
    unit: &Unit,
    global_excludes: &[String],
) -> Result<Option<PendingUnit>> {
    let Some(path) = unit.current_path.as_deref() else {
        return Ok(None);
    };
    let unit_path = Path::new(path);
    if !unit_dir_present(unit_path)? {
        // Vanished — sync's job to mark `missing`, not this scan's.
        return Ok(None);
    }

    let fresh = walk_fingerprint(unit_path, global_excludes)?;
    classify_from_walk(conn, unit, unit_path, fresh)
}

/// The post-walk half of `classify`: compare an already-computed fresh walk
/// against the unit's latest snapshot. Split out (issue #285) so
/// `pending_units_for_collection` can run the fallible walk step itself,
/// catch ONLY a failure of that step — a bad dotfile or an unreadable entry,
/// see `walk_fingerprint`'s doc comment — and refuse
/// just that unit, while every error this half can still raise (a
/// `Database` error from `content_match`'s queries) stays a hard `Err` for
/// the whole scan. `classify` itself is behaviourally UNCHANGED by this
/// split: it still calls straight through with `?`, for every caller that
/// must not distinguish the two failure kinds (`unit info --dirty`,
/// `report dirty`, `mark-tape-only`'s guard).
fn classify_from_walk(
    conn: &Connection,
    unit: &Unit,
    unit_path: &Path,
    fresh: Vec<FileStamp>,
) -> Result<Option<PendingUnit>> {
    let estimated_bytes: u64 = fresh.iter().map(|f| f.size_bytes.max(0) as u64).sum();

    // Review 15 Q7 (X4-3): the newest LIVE version, as `snapshot create`
    // compares against; a unit with none is not archived.
    let Some((snapshot_id, _version, status)) = content_match::latest_live_snapshot(conn, unit.id)?
    else {
        return Ok(Some(PendingUnit {
            unit: unit.clone(),
            reason: PendingReason::New,
            estimated_bytes,
            changes: FingerprintDiff::default(),
        }));
    };

    let changes = content_match::matches_snapshot(
        conn,
        snapshot_id,
        &unit.checksum_mode,
        unit_path,
        &fresh,
        crate::staging::validate::hash_source_file,
    )?;
    if changes.is_empty() {
        // The source equals the newest snapshot. That is clean only when the
        // snapshot is not waiting to be staged (#529): a `created` row has no
        // stage set, so a `stage create` that failed or never ran left the
        // newest content on no tape. (`staged` holds its slices, awaiting a
        // write; `current` is written. A dead row is never compared: the
        // newest live one is.)
        if status == "created" {
            return Ok(Some(PendingUnit {
                unit: unit.clone(),
                reason: PendingReason::Unstaged,
                estimated_bytes,
                changes,
            }));
        }
        return Ok(None);
    }
    Ok(Some(PendingUnit {
        unit: unit.clone(),
        reason: PendingReason::Dirty,
        estimated_bytes,
        changes,
    }))
}

/// All pending units for one collection: active units under its root, each
/// classified. Only `'active'` units are considered — `missing` units have
/// no directory to walk, and `tape_only`/`retired` are deliberate operator
/// states this module never second-guesses.
///
/// `global_excludes` (issue #49) is threaded straight through to the walk
/// for every unit — required so `collection sync|status|plan|run` (this
/// function's callers) agree with `unit info --dirty`/`report dirty`
/// about which units are dirty. Without it, once `staging::walk_directory`
/// starts filtering `config.defaults.global_excludes` out of the `files`
/// table (this same issue), any caller here that kept comparing against an
/// unfiltered fresh walk would report a permanent phantom `added` entry for
/// every globally-excluded file — worse than the pre-fix gap, not a
/// continuation of it.
///
/// **Issue #285 / ADR-0012's 2026-09-22 amendment.** Before this fix, this
/// function ran `classify(...)?` in the loop below, so one unit whose own
/// dotfile could not be parsed made the whole scan return `Err` — and every
/// caller (`collection plan|status|sync|run`) propagated that `Err` all the
/// way up, archiving ZERO of N units where N-1 were archivable. This is the
/// single funnel all four commands share, so the fix lives here once: the
/// walk step (which fails on a bad dotfile or an unreadable entry — see
/// `walk_fingerprint`'s doc comment) is run and matched directly instead of
/// going through `classify`, so a per-unit failure is caught and
/// recorded in [`PendingScan::refused`] instead of aborting the loop. A DB
/// error from the content-match half (`classify_from_walk`'s own `?`) is
/// NOT a per-unit fault — it says nothing about any one unit's file — and
/// still propagates as a hard `Err` for the whole call, exactly as before.
pub fn pending_units_for_collection(
    conn: &Connection,
    lib: &CollectionConfig,
    global_excludes: &[String],
) -> Result<PendingScan> {
    pending_units_with_overlay(conn, lib, global_excludes, &PathOverlay::default())
}

/// The moves and reactivations a `collection sync` found, as the catalog
/// will record them (ADR-0012 item 220). A dry run records none in the
/// catalog, so its pending scan reads the catalog through this instead and
/// counts what the real run, which has recorded them, counts.
#[derive(Debug, Default, Clone)]
pub struct PathOverlay {
    /// A unit's new folder, by unit id.
    pub moved: HashMap<i64, String>,
    /// Units `missing` in the catalog whose folder is back.
    pub reactivated: HashSet<i64>,
    /// Folders a dry run would register: the real run walks each once
    /// registered, so the scan walks them too and refuses what it cannot
    /// read, as the real run does. Each is `(unit name, absolute path)`.
    pub created: Vec<(String, String)>,
}

/// [`pending_units_for_collection`], over the catalog with `overlay`'s moves
/// and reactivations applied. The same statements: one listing of the
/// units, then each unit's own.
pub fn pending_units_with_overlay(
    conn: &Connection,
    lib: &CollectionConfig,
    global_excludes: &[String],
    overlay: &PathOverlay,
) -> Result<PendingScan> {
    let root = super::canonical_root(lib)?;
    let units = crate::db::queries::list_units(conn, None, None)?
        .into_iter()
        .filter_map(|mut u| {
            if let Some(path) = overlay.moved.get(&u.id) {
                u.current_path = Some(path.clone());
            }
            if overlay.reactivated.contains(&u.id) {
                u.status = "active".to_string();
            }
            let under = u
                .current_path
                .as_deref()
                .is_some_and(|p| super::is_under_root(p, &root));
            under.then_some(u)
        });
    let mut scan = PendingScan::default();
    for unit in units.filter(|u| u.status == "active") {
        let Some(path) = unit.current_path.as_deref() else {
            continue;
        };
        let unit_path = Path::new(path);
        match unit_dir_present(unit_path) {
            Ok(true) => {}
            // Vanished — sync's job to mark `missing`, not this scan's.
            Ok(false) => continue,
            Err(e) => {
                scan.refused.push(RefusedUnit {
                    unit_name: unit.name.clone(),
                    path: unit_path.join(".tapectl-unit.toml").display().to_string(),
                    reason: e.to_string(),
                });
                continue;
            }
        }

        let fresh = match walk_fingerprint(unit_path, global_excludes) {
            Ok(f) => f,
            Err(e) => {
                // The offending unit is REFUSED, never best-effort
                // archived with its excludes silently dropped (ADR-0012's
                // 2026-09-22 amendment) or with what could not be read left
                // out (item 358, Q88); the reason names what failed, and the
                // loop continues to every other unit.
                scan.refused.push(RefusedUnit {
                    unit_name: unit.name.clone(),
                    path: unit_path.join(".tapectl-unit.toml").display().to_string(),
                    reason: e.to_string(),
                });
                continue;
            }
        };
        if let Some(p) = classify_from_walk(conn, &unit, unit_path, fresh)? {
            scan.pending.push(p);
        }
    }
    // A folder a dry run would register is walked as the real run walks it
    // once registered (item 220). It has no snapshot, so it would be `New`:
    // the caller counts it; what the walk cannot read is refused here.
    for (name, abs) in &overlay.created {
        if let Err(e) = walk_fingerprint(Path::new(abs), global_excludes) {
            scan.refused.push(RefusedUnit {
                unit_name: name.clone(),
                path: Path::new(abs)
                    .join(".tapectl-unit.toml")
                    .display()
                    .to_string(),
                reason: e.to_string(),
            });
        }
    }
    Ok(scan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db;
    use rusqlite::params;

    fn seed_unit(conn: &Connection, path: &Path) -> i64 {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .ok(); // may already exist across calls in one test; ignore
        let tenant_id: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 't'", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES (?1, ?1, ?2, ?3, 'active')",
            params![
                uuid::Uuid::new_v4().to_string(),
                tenant_id,
                path.to_string_lossy().to_string()
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn a_unit_with_no_snapshot_is_new() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let unit = crate::db::queries::get_unit_by_uuid(
            &conn,
            &conn
                .query_row(
                    "SELECT uuid FROM units WHERE id = ?1",
                    params![unit_id],
                    |r| r.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap()
        .unwrap();

        let p = classify(&conn, &unit, &[])
            .unwrap()
            .expect("must be pending");
        assert_eq!(p.reason, PendingReason::New);
        assert_eq!(p.estimated_bytes, 5);
    }

    #[test]
    fn a_unit_whose_snapshot_matches_current_disk_is_not_pending() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();

        // Simulate a real snapshot_create by using it directly.
        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "freshly snapshotted, unchanged unit must not be pending"
        );
    }

    /// ADR-0012 item 297 (#569): names that are not UTF-8, and one with a
    /// backslash, are recorded by the snapshot in the escaped form and walked
    /// again in the same form, so a unit holding them is NOT changed after
    /// its snapshot, in either checksum mode. Before, the walk here was lossy
    /// and every such unit was reported changed for ever.
    #[test]
    fn a_unit_with_names_that_are_not_utf8_is_not_changed_after_its_snapshot() {
        use std::os::unix::ffi::OsStrExt;
        for mode in ["mtime_size", "sha256"] {
            let conn = db::open_memory().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            for name in [&b"caf\xe9.txt"[..], b"back\\slash.txt", b"plain.txt"] {
                std::fs::write(tmp.path().join(std::ffi::OsStr::from_bytes(name)), b"hello")
                    .unwrap();
            }
            std::fs::create_dir(tmp.path().join(std::ffi::OsStr::from_bytes(b"d\xff"))).unwrap();
            std::fs::write(
                tmp.path()
                    .join(std::ffi::OsStr::from_bytes(b"d\xff"))
                    .join(std::ffi::OsStr::from_bytes(b"in\xe9")),
                b"nested",
            )
            .unwrap();
            let unit_id = seed_unit(&conn, tmp.path());
            conn.execute(
                "UPDATE units SET checksum_mode = ?1 WHERE id = ?2",
                params![mode, unit_id],
            )
            .unwrap();
            let unit_uuid: String = conn
                .query_row(
                    "SELECT uuid FROM units WHERE id = ?1",
                    params![unit_id],
                    |r| r.get(0),
                )
                .unwrap();
            let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
                .unwrap()
                .unwrap();
            crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
            conn.execute("UPDATE snapshots SET status = 'current'", [])
                .unwrap();
            if mode == "sha256" {
                // A baseline for the hash comparison to read: what a stage records.
                conn.execute(
                    "UPDATE file_versions SET sha256 = zeroblob(32) WHERE kind = 1",
                    [],
                )
                .unwrap();
                let hash = crate::db::files::sha256_from_hex(&format!("{:x}", {
                    use sha2::Digest;
                    sha2::Sha256::digest(b"hello")
                }))
                .unwrap();
                conn.execute(
                    "UPDATE file_versions SET sha256 = ?1 WHERE size_bytes = 5",
                    params![hash.to_vec()],
                )
                .unwrap();
                let nested = crate::db::files::sha256_from_hex(&format!("{:x}", {
                    use sha2::Digest;
                    sha2::Sha256::digest(b"nested")
                }))
                .unwrap();
                conn.execute(
                    "UPDATE file_versions SET sha256 = ?1 WHERE size_bytes = 6",
                    params![nested.to_vec()],
                )
                .unwrap();
            }
            assert!(
                classify(&conn, &unit, &[]).unwrap().is_none(),
                "{mode}: a freshly snapshotted unit holding such names must not be pending"
            );
            // Positive control: the names ARE in the snapshot, escaped, and a
            // real change to one of them is seen.
            let recorded: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM paths WHERE path IN ('caf\\xe9.txt', 'back\\\\slash.txt', 'd\\xff/in\\xe9')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(recorded, 3, "{mode}");
            std::fs::write(
                tmp.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt")),
                b"changed!",
            )
            .unwrap();
            assert!(
                classify(&conn, &unit, &[]).unwrap().is_some(),
                "{mode}: a change to a name that is not UTF-8 is seen"
            );
        }
    }

    /// Round 9 side note: a unit directory behind an unsearchable parent is an
    /// error, never "clean". Skips loudly as root (root reads everything).
    #[test]
    fn an_unreachable_unit_directory_is_unreadable_not_clean() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            eprintln!("SKIPPED: running as root, mode 000 does not stop it");
            return;
        }
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("locked");
        let unit_dir = parent.join("unit");
        std::fs::create_dir_all(&unit_dir).unwrap();
        let unit_id = seed_unit(&conn, &unit_dir);
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        // Positive control: reachable and empty reads as a result, not an error.
        assert!(classify(&conn, &unit, &[]).is_ok());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = classify(&conn, &unit, &[]);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = got.expect_err("an unreachable unit directory must be an error, not clean");
        assert!(err.to_string().starts_with("unreadable:"), "{err}");
    }

    #[test]
    fn a_unit_changed_since_its_snapshot_is_dirty() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        // Mutate after the snapshot: add a new file.
        std::fs::write(tmp.path().join("g.txt"), b"world!!").unwrap();

        let p = classify(&conn, &unit, &[]).unwrap().expect("must be dirty");
        assert_eq!(p.reason, PendingReason::Dirty);
        assert_eq!(p.estimated_bytes, 5 + 7);
        // issue #36: the specific change must be named, not just "dirty".
        assert_eq!(p.changes.added, vec!["g.txt".to_string()]);
        assert!(p.changes.removed.is_empty());
        assert!(p.changes.modified.is_empty());
    }

    /// ADR-0012, 2026-10-07 item 24 (#378): a version recorded with the
    /// unit's dotfile among its files (every production snapshot so far)
    /// compares clean against a walk that finds the dotfile rewritten, at
    /// another size and mtime.
    #[test]
    fn a_rewritten_unit_dotfile_is_not_content() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let dotfile_text = |name: &str| {
            format!(
                "[unit]\nuuid = \"u-1\"\nname = \"{name}\"\n\
                 created = \"2026-01-01T00:00:00Z\"\ntenant = \"t\"\n"
            )
        };
        std::fs::write(tmp.path().join(".tapectl-unit.toml"), dotfile_text("one")).unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        let snap = crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();
        assert_eq!(
            crate::db::files::fixture::count(&conn, snap, Some(".tapectl-unit.toml")),
            1,
            "the dotfile is still recorded"
        );
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let dotfile = tmp.path().join(".tapectl-unit.toml");
        std::fs::write(&dotfile, dotfile_text("one, renamed")).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dotfile)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "the unit-root dotfile is not content"
        );

        // Positive control: a real content change beside it is still seen,
        // and the dotfile is not named among the changes.
        std::fs::write(tmp.path().join("f.txt"), b"hello, world").unwrap();
        let p = classify(&conn, &unit, &[]).unwrap().expect("must be dirty");
        assert_eq!(p.changes.modified, vec!["f.txt".to_string()]);
    }

    #[test]
    fn a_removed_file_is_named_in_the_dirty_changes() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("f.txt");
        std::fs::write(&file_path, b"hello").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        std::fs::remove_file(&file_path).unwrap();

        let p = classify(&conn, &unit, &[]).unwrap().expect("must be dirty");
        assert_eq!(p.reason, PendingReason::Dirty);
        assert_eq!(p.changes.removed, vec!["f.txt".to_string()]);
        assert!(p.changes.added.is_empty());
        assert!(p.changes.modified.is_empty());
    }

    #[test]
    fn a_modified_file_is_named_in_the_dirty_changes() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("f.txt");
        std::fs::write(&file_path, b"hello").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        // A different size is enough for mtime_size to see this without
        // needing to fuss with mtime precision.
        std::fs::write(&file_path, b"hello, world! this content is now longer").unwrap();

        let p = classify(&conn, &unit, &[]).unwrap().expect("must be dirty");
        assert_eq!(p.reason, PendingReason::Dirty);
        assert_eq!(p.changes.modified, vec!["f.txt".to_string()]);
        assert!(p.changes.added.is_empty());
        assert!(p.changes.removed.is_empty());
    }

    /// Sets a file's mtime back to `mtime` after its content has already
    /// been rewritten — used by the `sha256` checksum_mode tests to
    /// construct the one case `mtime_size` cannot see: identical size,
    /// identical mtime, different bytes. `std::fs::File::set_modified` is
    /// stable stdlib (1.75+); no new crate needed for this.
    fn restore_mtime(path: &Path, mtime: std::time::SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    #[test]
    fn mtime_size_mode_does_not_catch_a_same_size_same_mtime_content_change() {
        // Contrast for the sha256-mode test below: the default
        // checksum_mode is deliberately blind to this exact edit (issue
        // #36) — that blindness is mtime_size's whole reason for being
        // fast, not a bug the sha256 test is fixing.
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("f.txt");
        std::fs::write(&file_path, b"original content!").unwrap();
        let unit_id = seed_unit(&conn, tmp.path()); // checksum_mode stays default 'mtime_size'
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        assert_eq!(unit.checksum_mode, "mtime_size");
        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        let mtime_before = std::fs::metadata(&file_path).unwrap().modified().unwrap();
        std::fs::write(&file_path, b"REPLACED content!").unwrap(); // same length (17 bytes)
        restore_mtime(&file_path, mtime_before);

        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "mtime_size must stay blind to a same-size-same-mtime content \
             change — that tradeoff is documented, not a bug"
        );
    }

    #[test]
    fn sha256_mode_catches_a_same_size_same_mtime_content_change() {
        // The one edit mtime_size cannot catch (issue #36): same path, same
        // size, same mtime, different bytes. Only checksum_mode = 'sha256'
        // compares content — see the mtime_size contrast test above.
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("f.txt");
        std::fs::write(&file_path, b"original content!").unwrap();

        let unit_id = seed_unit(&conn, tmp.path());
        conn.execute(
            "UPDATE units SET checksum_mode = 'sha256' WHERE id = ?1",
            params![unit_id],
        )
        .unwrap();
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        assert_eq!(unit.checksum_mode, "sha256");

        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();

        // A written snapshot: `created` would read Unstaged (#529).

        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        // Establish the sha256 baseline for the original content — what a
        // real `stage_create` would have backfilled via the exact same
        // `hash_source_file` this scan reuses.
        let (original_hash, _) =
            crate::staging::validate::hash_source_file(&file_path, "f.txt").unwrap();
        conn.execute(
            "UPDATE file_versions SET sha256 = ?1
             WHERE path_id = (SELECT id FROM paths WHERE path = 'f.txt')",
            params![crate::db::files::sha256_from_hex(&original_hash)
                .unwrap()
                .as_slice()],
        )
        .unwrap();

        // Replace the content with different bytes of the SAME length,
        // then restore the original mtime — mtime_size alone sees no
        // change at all.
        let mtime_before = std::fs::metadata(&file_path).unwrap().modified().unwrap();
        std::fs::write(&file_path, b"REPLACED content!").unwrap();
        restore_mtime(&file_path, mtime_before);

        let p = classify(&conn, &unit, &[])
            .unwrap()
            .expect("sha256 mode must catch a content change mtime_size cannot see");
        assert_eq!(p.reason, PendingReason::Dirty);
        assert_eq!(p.changes.modified, vec!["f.txt".to_string()]);
        assert!(p.changes.added.is_empty());
        assert!(p.changes.removed.is_empty());
    }

    #[test]
    fn sha256_mode_falls_back_to_mtime_size_when_no_baseline_hash_was_ever_recorded() {
        // A unit that has only ever been `snapshot create`d, never staged,
        // has no `files.sha256` baseline at all (issue #36's documented
        // fallback): sha256 mode must not spuriously flag it dirty just
        // because there is nothing to hash-compare against — mtime_size's
        // "unchanged" verdict is authoritative for such a file.
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();

        let unit_id = seed_unit(&conn, tmp.path());
        conn.execute(
            "UPDATE units SET checksum_mode = 'sha256' WHERE id = ?1",
            params![unit_id],
        )
        .unwrap();
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();

        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();

        // A written snapshot: `created` would read Unstaged (#529).

        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();
        // Never staged — files.sha256 stays NULL for f.txt.

        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "sha256 mode must fall back to the mtime_size verdict when no \
             baseline hash exists, not report a spurious change"
        );
    }

    #[test]
    fn sha256_mode_excludes_a_symlink_from_hash_comparison() {
        // Traps (issue #36): a symlink's recorded size_bytes is lstat's
        // target-string length, not content (issue #33/H7) — it has no
        // content sha256 to compare. If hash comparison were applied to
        // it anyway, every symlink-containing unit would report dirty
        // forever. Must be judged by mtime/size alone, exactly like the
        // NULL-baseline fallback above.
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("target.txt"), b"hi").unwrap();
        std::os::unix::fs::symlink("target.txt", tmp.path().join("link")).unwrap();

        let unit_id = seed_unit(&conn, tmp.path());
        conn.execute(
            "UPDATE units SET checksum_mode = 'sha256' WHERE id = ?1",
            params![unit_id],
        )
        .unwrap();
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();

        // snapshot_create's real walk records the symlink's file_type
        // ('symlink') and leaves its sha256 NULL — nothing to backfill.
        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        // Run the scan twice: the trap is specifically about a symlink
        // being flagged dirty *forever*, not just once.
        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "sha256 mode must not flag a symlink dirty for lacking a content hash"
        );
        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "must stay clean on a second scan too — not perpetually dirty"
        );
    }

    #[test]
    fn sha256_mode_reports_an_unreadable_file_instead_of_aborting_the_scan() {
        // `report dirty` sweeps every unit, so a single unreadable file
        // must not propagate an error and kill the whole report — a
        // diagnostic command that refuses to diagnose. It is reported as
        // changed ("cannot prove clean") and the scan continues.
        use std::os::unix::fs::PermissionsExt;

        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let unreadable = tmp.path().join("locked.txt");
        std::fs::write(&unreadable, b"secret").unwrap();

        let unit_id = seed_unit(&conn, tmp.path());
        conn.execute(
            "UPDATE units SET checksum_mode = 'sha256' WHERE id = ?1",
            params![unit_id],
        )
        .unwrap();
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();

        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();

        // A written snapshot: `created` would read Unstaged (#529).

        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();
        // snapshot_create leaves sha256 NULL (only staging populates it),
        // and a NULL baseline is skipped — so give it one, which is what a
        // previously-staged unit would have.
        conn.execute(
            "UPDATE file_versions
             SET sha256 = unhex('aa00bb11cc22dd33ee44ff55aa66bb77cc88dd99ee00ff11aa22bb33cc44dd55')
             WHERE path_id = (SELECT id FROM paths WHERE path = 'locked.txt')",
            [],
        )
        .unwrap();

        // Size and mtime are untouched, so the mtime_size fingerprint still
        // matches and the scan reaches the hash comparison.
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&unreadable).is_ok() {
            // Running as root, where mode 0o000 is not enforced — the
            // precondition cannot be established, so this proves nothing.
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }

        let pending = classify(&conn, &unit, &[])
            .expect("an unreadable file must not abort the scan")
            .expect("the unit must be reported dirty, not silently clean");
        assert_eq!(pending.reason, PendingReason::Dirty);
        assert!(
            pending.changes.modified.contains(&"locked.txt".to_string()),
            "the unreadable file must be surfaced as changed, got {:?}",
            pending.changes
        );

        // Restore so TempDir cleanup can remove it.
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn a_unit_whose_directory_has_vanished_is_not_pending() {
        // classify() must not be sync's vanished-detector — that lives in
        // `collection::sync` and marks the unit `missing` instead.
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        let unit_id = seed_unit(&conn, &gone);
        std::fs::remove_dir_all(&gone).unwrap();

        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();

        assert!(classify(&conn, &unit, &[]).unwrap().is_none());
    }

    /// Q88: a subtree the walk cannot read is an error naming the unit
    /// unreadable, not a set of files that "were removed".
    #[test]
    fn an_unreadable_subtree_is_an_error_not_removed_files() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("f.txt"), b"x").unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let enforced = std::fs::read_dir(&sub).is_err();
        let walked = walk_fingerprint(tmp.path(), &[]);
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !enforced {
            return; // root: mode 0o000 is not enforced, nothing to prove
        }
        let err = walked.expect_err("a subtree that cannot be read must not walk clean");
        assert!(err.to_string().contains("unreadable"), "{err}");
    }

    /// Q88: an unreadable folder inside a pruned subtree is never entered, as
    /// `walk_directory` never enters it.
    #[test]
    fn an_unreadable_folder_inside_a_pruned_subtree_does_not_fail_the_walk() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("keep.txt"), b"x").unwrap();
        let deep = tmp.path().join(".cache/deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o000)).unwrap();
        let excludes = vec![".cache/".to_string()];
        let walked = walk_fingerprint(tmp.path(), &excludes);
        let directory = crate::staging::walk_directory_relative_paths_for_test(
            tmp.path().to_str().unwrap(),
            &excludes,
        );
        std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o755)).unwrap();
        directory.expect("walk_directory prunes it");
        let paths: Vec<String> = walked
            .expect("a pruned subtree must not be read")
            .into_iter()
            .map(|f| f.path)
            .collect();
        // The pruned folder itself is listed, empty (review 15 Q19): its
        // path is content, what is under it is not read.
        assert_eq!(paths, [".cache", "keep.txt"]);
    }

    // ── issue #49: shared exclude matcher, walk_directory/walk_fingerprint lockstep ──

    /// THE anti-regression guard (write this first; it must fail against
    /// the pre-#49 code): for the same directory and the same exclude
    /// configuration, `staging::walk_directory` and this module's
    /// `walk_fingerprint` must enumerate the identical relative-path set.
    /// Pre-#49, both walks are unfiltered, so the pure equality half of
    /// this assertion would trivially pass even on broken code (two
    /// scanners agreeing on the same wrong answer isn't proof of
    /// correctness) — the exclusion-content assertions below are what
    /// actually fail pre-fix, and are the real proof this landed.
    ///
    /// Issue #49 (second half): extended with a **globally**-excluded
    /// fixture (`data.cache`, matched only by `global_excludes`, disjoint
    /// from the dotfile's own `*.tmp`/`Thumbs.db` patterns) so this guard
    /// also covers the global half, not just the dotfile half the first
    /// half of the ticket landed.
    #[test]
    fn walk_directory_and_walk_fingerprint_enumerate_identical_paths_for_excluded_fixture() {
        let tmp = tempfile::tempdir().unwrap();
        crate::unit::dotfile::write_dotfile(
            &tmp.path().join(".tapectl-unit.toml"),
            &crate::unit::dotfile::UnitDotfile {
                uuid: "u-1".into(),
                name: "fixture".into(),
                created: "2026-01-01T00:00:00Z".into(),
                tags: vec![],
                tenant: "t".into(),
                archive_set: None,
                checksum_mode: Some("mtime_size".into()),
                compression: Some("none".into()),
                compression_level: None,
                slice_size: None,
                warehouse_copies: None,
                copies_at: None,
                exclude_patterns: vec!["*.tmp".into(), "Thumbs.db".into()],
            },
        )
        .unwrap();
        let global_excludes = vec!["*.cache".to_string()];
        std::fs::write(tmp.path().join("keep.txt"), b"keep me").unwrap();
        std::fs::write(tmp.path().join("junk.tmp"), b"junk").unwrap();
        std::fs::write(tmp.path().join("Thumbs.db"), b"thumbnail cache").unwrap();
        std::fs::write(tmp.path().join("data.cache"), b"globally-excluded junk").unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        std::fs::write(tmp.path().join("sub/nested.tmp"), b"nested junk").unwrap();
        std::fs::write(tmp.path().join("sub/nested_keep.txt"), b"nested keep").unwrap();

        let mut from_directory = crate::staging::walk_directory_relative_paths_for_test(
            tmp.path().to_str().unwrap(),
            &global_excludes,
        )
        .unwrap();
        from_directory.sort();

        let from_fingerprint: Vec<String> = walk_fingerprint(tmp.path(), &global_excludes)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect(); // walk_fingerprint's own output is already sorted

        assert_eq!(
            from_directory, from_fingerprint,
            "walk_directory and walk_fingerprint must enumerate the identical \
             relative-path set for the same exclude configuration (issue #49) — \
             got walk_directory={from_directory:?}"
        );

        // Proves the fix itself, not just mutual agreement: the excluded
        // files must actually be gone from both sides, and the kept ones
        // must still be present on both sides. `data.cache` is matched only
        // by `global_excludes`, never by the dotfile — its absence is the
        // proof this test guards the global half, not just the dotfile half.
        for excluded in ["junk.tmp", "Thumbs.db", "sub/nested.tmp", "data.cache"] {
            assert!(
                !from_directory.contains(&excluded.to_string()),
                "{excluded} must be excluded from walk_directory, got {from_directory:?}"
            );
            assert!(
                !from_fingerprint.contains(&excluded.to_string()),
                "{excluded} must be excluded from walk_fingerprint, got {from_fingerprint:?}"
            );
        }
        for kept in ["keep.txt", "sub/nested_keep.txt"] {
            assert!(
                from_directory.contains(&kept.to_string()),
                "{kept} must still be recorded by walk_directory, got {from_directory:?}"
            );
            assert!(
                from_fingerprint.contains(&kept.to_string()),
                "{kept} must still be recorded by walk_fingerprint, got {from_fingerprint:?}"
            );
        }
    }

    /// Issue #359: a directory pattern (`name/`) prunes that directory's
    /// whole subtree -- in both walks alike, from either pattern layer, and
    /// ignoring case like every other exclude.
    #[test]
    fn both_walks_prune_a_directory_pattern_subtree_identically() {
        let tmp = tempfile::tempdir().unwrap();
        crate::unit::dotfile::write_dotfile(
            &tmp.path().join(".tapectl-unit.toml"),
            &crate::unit::dotfile::UnitDotfile {
                uuid: "u-1".into(),
                name: "fixture".into(),
                created: "2026-01-01T00:00:00Z".into(),
                tags: vec![],
                tenant: "t".into(),
                archive_set: None,
                checksum_mode: None,
                compression: None,
                compression_level: None,
                slice_size: None,
                warehouse_copies: None,
                copies_at: None,
                exclude_patterns: vec![".cache/".into()],
            },
        )
        .unwrap();
        let global_excludes = vec!["node_modules/".to_string()];
        for d in [".cache/deep", "src/.CACHE", "web/node_modules/pkg", "keep"] {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        for f in [
            ".cache/c1",
            ".cache/deep/c2",
            "src/.CACHE/c3",
            "web/node_modules/pkg/index.js",
            "web/app.js",
            "keep/k.txt",
        ] {
            std::fs::write(tmp.path().join(f), f.as_bytes()).unwrap();
        }

        let mut from_directory = crate::staging::walk_directory_relative_paths_for_test(
            tmp.path().to_str().unwrap(),
            &global_excludes,
        )
        .unwrap();
        from_directory.sort();
        let from_fingerprint: Vec<String> = walk_fingerprint(tmp.path(), &global_excludes)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();

        assert_eq!(from_directory, from_fingerprint);
        assert_eq!(
            from_fingerprint,
            vec![
                ".cache".to_string(),
                ".tapectl-unit.toml".to_string(),
                "keep".to_string(),
                "keep/k.txt".to_string(),
                "src".to_string(),
                "src/.CACHE".to_string(),
                "web".to_string(),
                "web/app.js".to_string(),
                "web/node_modules".to_string(),
            ],
            "everything under .cache/ (any case, any depth) and node_modules/ must be gone; \
             each pruned folder itself is kept, empty (review 15 Q19: folders are listed)"
        );
    }

    /// An existing unit's dotfile keeps its
    /// fingerprint across the rewrite every unit command does (`unit tag`,
    /// `unit rename`, `tenant reassign`: `read_dotfile` then
    /// `write_dotfile`): the same walk, the same paths and sizes, and the
    /// dotfile's own bytes unchanged. (Its mtime moves with any rewrite; the
    /// dotfile is not content either way, ADR-0012 item 24.)
    #[test]
    fn a_rewrite_leaves_an_existing_dotfiles_fingerprint_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".tapectl-unit.toml");
        let existing = "[unit]\nuuid = \"u-1\"\nname = \"fixture\"\n\
                        created = \"2026-01-01T00:00:00Z\"\ntags = []\ntenant = \"t\"\n\n\
                        [policy]\ncompression = \"none\"\n\n\
                        [excludes]\npatterns = [\"*.tmp\"]\n";
        std::fs::write(&path, existing).unwrap();
        std::fs::write(tmp.path().join("keep.txt"), b"keep me").unwrap();
        std::fs::write(tmp.path().join("junk.tmp"), b"junk").unwrap();
        let sized = |stamps: Vec<FileStamp>| -> Vec<(String, i64)> {
            stamps.into_iter().map(|f| (f.path, f.size_bytes)).collect()
        };
        let before = sized(walk_fingerprint(tmp.path(), &[]).unwrap());

        let df = crate::unit::dotfile::read_dotfile(&path).unwrap();
        crate::unit::dotfile::write_dotfile(&path, &df).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        assert_eq!(sized(walk_fingerprint(tmp.path(), &[]).unwrap()), before);
        assert_eq!(
            before,
            vec![
                (".tapectl-unit.toml".to_string(), existing.len() as i64),
                ("keep.txt".to_string(), 7),
            ]
        );
    }

    #[test]
    fn walk_fingerprint_with_no_excludes_at_all_behaves_exactly_as_before() {
        // The true no-excludes case (issue #49 trap: "do NOT break units
        // with no excludes configured") — no dotfile AND an empty
        // `global_excludes` slice, so nothing is excluded and every
        // non-directory file is enumerated, unchanged. (The case where
        // `global_excludes` is non-empty but there is no dotfile is the
        // ticket's own headline scenario — see
        // `walk_fingerprint_applies_global_excludes_even_with_no_dotfile_at_all`
        // below.)
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"a").unwrap();
        std::fs::write(
            tmp.path().join("Thumbs.db"),
            b"not excluded with no dotfile and no global_excludes",
        )
        .unwrap();

        let fresh = walk_fingerprint(tmp.path(), &[]).unwrap();
        let paths: Vec<&str> = fresh.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"a.txt"));
        assert!(
            paths.contains(&"Thumbs.db"),
            "with no dotfile exclude_patterns and no global_excludes, nothing \
             is filtered — matches pre-#49 behavior exactly"
        );
    }

    /// Issue #49 (second half): the ticket's own headline gap, exercised
    /// directly on `walk_fingerprint` — a real default global-exclude
    /// pattern (`Thumbs.db`) must be filtered even with NO dotfile
    /// override, once `global_excludes` is passed through.
    #[test]
    fn walk_fingerprint_applies_global_excludes_even_with_no_dotfile_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"a").unwrap();
        std::fs::write(tmp.path().join("Thumbs.db"), b"thumbnail cache junk").unwrap();

        let global_excludes = vec!["Thumbs.db".to_string()];
        let fresh = walk_fingerprint(tmp.path(), &global_excludes).unwrap();
        let paths: Vec<&str> = fresh.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"a.txt"), "non-excluded file must remain");
        assert!(
            !paths.contains(&"Thumbs.db"),
            "a globally-excluded file must be filtered even with no dotfile \
             override at all — got {paths:?}"
        );
    }

    /// Direct proof of the property `unit info --dirty` and `collection
    /// status` rely on (both call `classify` unmodified): a unit whose
    /// only "changed" file is dotfile-excluded junk must classify as
    /// clean, and stay clean across a SECOND scan too — the #36 trap this
    /// guards against is specifically about *perpetual* dirtiness from an
    /// asymmetric walk, not a one-off false positive.
    #[test]
    fn a_unit_with_dotfile_excluded_junk_stays_clean_across_two_scans() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        crate::unit::dotfile::write_dotfile(
            &tmp.path().join(".tapectl-unit.toml"),
            &crate::unit::dotfile::UnitDotfile {
                uuid: "u-2".into(),
                name: "fixture2".into(),
                created: "2026-01-01T00:00:00Z".into(),
                tags: vec![],
                tenant: "t".into(),
                archive_set: None,
                checksum_mode: Some("mtime_size".into()),
                compression: Some("none".into()),
                compression_level: None,
                slice_size: None,
                warehouse_copies: None,
                copies_at: None,
                exclude_patterns: vec!["*.tmp".into()],
            },
        )
        .unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        std::fs::write(tmp.path().join("junk.tmp"), b"AAAA").unwrap();

        let unit_id = seed_unit(&conn, tmp.path());
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        crate::staging::snapshot_create(&conn, &unit.name, &Config::default()).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "excluded junk must not make a freshly-snapshotted unit dirty"
        );

        // The junk file changes (still excluded, still not tracked) — a
        // SIZE-changing edit, deliberately not just a same-size content
        // swap: `walk_fingerprint`'s `mtime_ns` is `meta.mtime()`
        // truncated to whole SECONDS (chrono::DateTime::from_timestamp(_,
        // 0)), so a same-size rewrite that lands within the same
        // wall-clock second as `snapshot_create` produces an IDENTICAL
        // mtime_size fingerprint regardless of whether exclusion filtering
        // runs at all — that would make this assertion pass for the wrong
        // reason (a genuine risk caught by mutation-testing this test: it
        // originally used a same-size edit and kept passing even with the
        // matcher neutralized to always return `false`). A size change is
        // unambiguously visible to mtime_size with no timing dependency,
        // so this assertion only passes when exclusion is what's actually
        // keeping the unit clean. Must stay clean, not just be clean once.
        std::fs::write(
            tmp.path().join("junk.tmp"),
            b"much bigger junk content now, definitely a different size",
        )
        .unwrap();
        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "must stay clean on a second scan too — not perpetually dirty \
             (issue #36's own trap)"
        );

        // Sanity check the other direction: a REAL (non-excluded) change
        // must still be caught — proves this test isn't vacuously passing
        // because classify() is broken in some other way.
        std::fs::write(tmp.path().join("f.txt"), b"hello, world! now longer").unwrap();
        let p = classify(&conn, &unit, &[])
            .unwrap()
            .expect("a real, non-excluded change must still be detected");
        assert_eq!(p.reason, PendingReason::Dirty);
        assert_eq!(p.changes.modified, vec!["f.txt".to_string()]);
    }

    /// Issue #49 (second half): the same `#36` perpetual-dirtiness trap as
    /// the dotfile test above, but for a unit with NO dotfile override at
    /// all — only `config.defaults.global_excludes`-shaped junk
    /// (`Thumbs.db`) — the ticket's own headline scenario, this time
    /// exercised through `classify` (the scan `unit info --dirty`,
    /// `report dirty`, and `collection status`/`sync`/`plan` all share)
    /// rather than through the full `stage_create` pipeline.
    #[test]
    fn a_unit_with_globally_excluded_junk_and_no_dotfile_stays_clean_across_two_scans() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        // No dotfile written at all for this unit — the common case.
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        std::fs::write(tmp.path().join("Thumbs.db"), b"AAAA").unwrap();

        let unit_id = seed_unit(&conn, tmp.path());
        let unit_uuid: String = conn
            .query_row(
                "SELECT uuid FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let unit = crate::db::queries::get_unit_by_uuid(&conn, &unit_uuid)
            .unwrap()
            .unwrap();
        let global_excludes = vec!["Thumbs.db".to_string()];
        let mut cfg = Config::default();
        cfg.defaults.global_excludes = global_excludes.clone();
        crate::staging::snapshot_create(&conn, &unit.name, &cfg).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        assert!(
            classify(&conn, &unit, &global_excludes).unwrap().is_none(),
            "globally-excluded junk must not make a freshly-snapshotted unit dirty"
        );

        // Size-changing edit — see the dotfile version of this test above
        // for why a same-size swap would pass for the wrong reason (mtime
        // truncated to whole seconds can make a same-second rewrite
        // indistinguishable regardless of whether exclusion runs at all).
        std::fs::write(
            tmp.path().join("Thumbs.db"),
            b"much bigger junk content now, definitely a different size",
        )
        .unwrap();
        assert!(
            classify(&conn, &unit, &global_excludes).unwrap().is_none(),
            "must stay clean on a second scan too — not perpetually dirty \
             (issue #36's own trap, now for the global-exclude half)"
        );

        // Sanity check the other direction: a REAL (non-excluded) change
        // must still be caught.
        std::fs::write(tmp.path().join("f.txt"), b"hello, world! now longer").unwrap();
        let p = classify(&conn, &unit, &global_excludes)
            .unwrap()
            .expect("a real, non-excluded change must still be detected");
        assert_eq!(p.reason, PendingReason::Dirty);
        assert_eq!(p.changes.modified, vec!["f.txt".to_string()]);
    }

    /// Proves the fix reaches the actual `collection status`/`sync`/`plan`
    /// entry point (`pending_units_for_collection`), not just `classify`
    /// directly — the exact regression the coordinator flagged as worse
    /// than the original bug: once `snapshot_create` starts filtering
    /// globals out of `files`, a caller of `pending_units_for_collection`
    /// that did NOT also receive `global_excludes` would see every
    /// globally-excluded file as a permanent phantom `added` entry.
    #[test]
    fn pending_units_for_collection_does_not_flag_globally_excluded_junk_as_pending() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 'media'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let root = tempfile::tempdir().unwrap();
        // Canonicalised before use: on a host where /tmp is a symlink (this
        // VM points it at /scratch), an un-canonicalised `current_path`
        // never prefix-matches `canonical_root`'s output, `units_under_root`
        // finds ZERO units, and every `is_empty()` assertion below passes
        // for the wrong reason (issue #285).
        let root_path = root.path().canonicalize().unwrap();
        let unit_dir = root_path.join("alpha");
        std::fs::create_dir_all(&unit_dir).unwrap();
        std::fs::write(unit_dir.join("f.txt"), b"hello").unwrap();
        std::fs::write(unit_dir.join("Thumbs.db"), b"AAAA").unwrap();

        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES (?1, 'testlib/alpha', ?2, ?3, 'active')",
            params![
                uuid::Uuid::new_v4().to_string(),
                tenant_id,
                unit_dir.to_string_lossy().to_string()
            ],
        )
        .unwrap();

        let global_excludes = vec!["Thumbs.db".to_string()];
        let mut cfg = Config::default();
        cfg.defaults.global_excludes = global_excludes.clone();
        crate::staging::snapshot_create(&conn, "testlib/alpha", &cfg).unwrap();
        // A written snapshot: `created` would read Unstaged (#529).
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();

        let lib = crate::config::CollectionConfig {
            name: "testlib".into(),
            root: root_path.to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        };

        let scan = pending_units_for_collection(&conn, &lib, &global_excludes).unwrap();
        assert!(
            scan.pending.is_empty(),
            "a freshly-snapshotted unit with only globally-excluded junk must \
             not be pending — got {:?}",
            scan.pending
        );
        assert!(scan.refused.is_empty());

        // Second scan: the junk file changes (still excluded) — must still
        // not be flagged (the #36 perpetual-dirtiness trap, at the
        // collection-scan entry point this time).
        std::fs::write(
            unit_dir.join("Thumbs.db"),
            b"much bigger junk content, definitely a different size",
        )
        .unwrap();
        let scan = pending_units_for_collection(&conn, &lib, &global_excludes).unwrap();
        assert!(
            scan.pending.is_empty(),
            "must stay clean on a second scan too — got {:?}",
            scan.pending
        );

        // THE POSITIVE CONTROL. Both assertions above are negative, and a
        // negative assertion cannot tell "the scan looked and correctly
        // found nothing" from "the scan never found this unit at all" — a
        // path mismatch, a status filter, a renamed root would all satisfy
        // them silently. Change a file that is NOT excluded and require the
        // SAME scan to flag the SAME unit: if this fails, the two
        // `is_empty()` assertions above were proving nothing.
        std::fs::write(unit_dir.join("f.txt"), b"hello, and then some more").unwrap();
        let scan = pending_units_for_collection(&conn, &lib, &global_excludes).unwrap();
        assert_eq!(
            scan.pending.len(),
            1,
            "the scan must actually REACH this unit — a non-excluded change \
             has to make it pending, or the is_empty() assertions above are \
             vacuous: {:?}",
            scan.pending
        );
        assert_eq!(scan.pending[0].unit.name, "testlib/alpha");
    }

    /// Issue #285 / ADR-0012's 2026-09-22 amendment ("an unparseable unit
    /// dotfile refuses that unit, not the collection"): three units, the
    /// MIDDLE one carrying the real issue #263 typo (`[excludes] pattern`,
    /// singular, instead of `patterns`). A one-unit fixture cannot
    /// distinguish "refuses only its own unit" from "refuses the whole
    /// collection" — both behaviours pass it — so three is the minimum. If
    /// this test fails with an `Err` instead of `Ok`, or with alpha/gamma
    /// missing from `pending`, the fix regressed to whole-collection abort.
    #[test]
    fn a_malformed_dotfile_refuses_only_its_own_unit() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 'media'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let root = tempfile::tempdir().unwrap();
        // Canonicalized up front: on this VM `/tmp` is itself a symlink
        // (to `/scratch/root-offload/tmp`), and `canonical_root` below
        // resolves `lib.root` through `std::fs::canonicalize` before
        // `units_under_root` string-compares it against each unit's
        // `current_path` — a raw, un-canonicalized path here would never
        // match and every unit would silently vanish from the scan (not
        // just the malformed one), which is exactly the false-pass shape
        // a purely negative assertion cannot catch on its own.
        let root_path = root.path().canonicalize().unwrap();
        for name in ["alpha", "beta", "gamma"] {
            let dir = root_path.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.txt"), b"hello").unwrap();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, current_path, status)
                 VALUES (?1, ?2, ?3, ?4, 'active')",
                params![
                    format!("u-{name}"),
                    format!("testlib/{name}"),
                    tenant_id,
                    dir.to_string_lossy().to_string()
                ],
            )
            .unwrap();
        }

        // beta's dotfile carries the real #263 typo — `pattern`, not
        // `patterns` — under `[excludes]`.
        let beta_dotfile = root_path.join("beta/.tapectl-unit.toml");
        std::fs::write(
            &beta_dotfile,
            r#"
[unit]
uuid = "u-beta"
name = "testlib/beta"
created = "2026-01-01T00:00:00Z"
tenant = "media"

[excludes]
pattern = ["*.tmp"]
"#,
        )
        .unwrap();

        let lib = crate::config::CollectionConfig {
            name: "testlib".into(),
            root: root_path.to_string_lossy().to_string(),
            tenant: "media".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        };

        let scan = pending_units_for_collection(&conn, &lib, &[])
            .expect("a per-unit dotfile fault must not abort the whole scan");

        let pending_names: Vec<&str> = scan.pending.iter().map(|p| p.unit.name.as_str()).collect();
        assert_eq!(
            scan.pending.len(),
            2,
            "alpha and gamma must still be pending, got {pending_names:?}"
        );
        assert!(pending_names.contains(&"testlib/alpha"));
        assert!(pending_names.contains(&"testlib/gamma"));
        assert!(
            !pending_names.contains(&"testlib/beta"),
            "the malformed unit must never appear in pending (not even best-effort), \
             got {pending_names:?}"
        );

        assert_eq!(scan.refused.len(), 1, "exactly one unit must be refused");
        assert_eq!(scan.refused[0].unit_name, "testlib/beta");
        assert_eq!(
            scan.refused[0].path,
            beta_dotfile.to_string_lossy().to_string(),
            "the refusal must name the exact dotfile path"
        );
        assert!(
            scan.refused[0].reason.contains("pattern"),
            "the refusal reason must name the offending key: {}",
            scan.refused[0].reason
        );
    }

    /// #529: v1 `current`, then the source is edited and `snapshot create`
    /// mints v2 `created`; `stage create` never runs. The source equals the
    /// newest snapshot, so the content-only scan said clean while the
    /// newest content was on no tape. It is pending, with a reason of its own.
    #[test]
    fn a_newest_snapshot_never_staged_is_pending_unstaged() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f.txt");
        std::fs::write(&file, b"hello").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let name: String = conn
            .query_row(
                "SELECT name FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let config = Config::default();
        crate::staging::snapshot_create(&conn, &name, &config).unwrap();
        conn.execute(
            "UPDATE snapshots SET status = 'current' WHERE unit_id = ?1",
            params![unit_id],
        )
        .unwrap();
        let unit = crate::db::queries::get_unit_by_name(&conn, &name)
            .unwrap()
            .unwrap();
        assert!(
            classify(&conn, &unit, &[]).unwrap().is_none(),
            "v1 is written: clean"
        );

        std::fs::write(&file, b"hello, a longer edit").unwrap();
        crate::staging::snapshot_create(&conn, &name, &config).unwrap();
        let p = classify(&conn, &unit, &[])
            .unwrap()
            .expect("v2 was never staged: pending");
        assert_eq!(p.reason, PendingReason::Unstaged);
        assert!(p.changes.is_empty(), "the source matches v2");

        // Once v2 holds a stage set it waits for a write, not for staging.
        conn.execute(
            "UPDATE snapshots SET status = 'staged' WHERE unit_id = ?1 AND version = 2",
            params![unit_id],
        )
        .unwrap();
        assert!(classify(&conn, &unit, &[]).unwrap().is_none());
    }

    /// Review 15 Q7 (X4-3, ADR-0012 item 365): the dirty scan and `snapshot
    /// create` both compare against the newest LIVE version. With the newest
    /// released (`reclaimable`) or purged, an unchanged source is clean and
    /// mints nothing, before the purge and after it; a changed one is dirty
    /// and mints a new version.
    #[test]
    fn a_dead_newest_version_is_judged_by_the_newest_live_one() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f.txt");
        std::fs::write(&file, b"hello").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let name: String = conn
            .query_row(
                "SELECT name FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let config = Config::default();
        crate::staging::snapshot_create(&conn, &name, &config).unwrap();
        conn.execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();
        // v2: the same content under another mtime, released.
        std::fs::write(&file, b"hello, a longer edit").unwrap();
        crate::staging::snapshot_create(&conn, &name, &config).unwrap();
        conn.execute(
            "UPDATE snapshots SET status = 'reclaimable' WHERE version = 2",
            [],
        )
        .unwrap();
        // Back to v1's content (size and mtime).
        let v1_mtime: i64 = conn
            .query_row(
                &format!(
                    "SELECT fv.mtime_ns FROM {} WHERE fv.snapshot_id = 1 AND p.path = 'f.txt'",
                    crate::db::files::VERSION_FILES
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        std::fs::write(&file, b"hello").unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(v1_mtime as u64);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(when)
            .unwrap();
        let unit = crate::db::queries::get_unit_by_name(&conn, &name)
            .unwrap()
            .unwrap();

        for stage in ["reclaimable", "purged"] {
            if stage == "purged" {
                crate::db::files::delete_version(&conn, 2).unwrap();
                conn.execute(
                    "UPDATE snapshots SET status = 'purged' WHERE version = 2",
                    [],
                )
                .unwrap();
            }
            assert!(
                classify(&conn, &unit, &[]).unwrap().is_none(),
                "{stage}: the source equals v1, the newest live version"
            );
            let out = crate::staging::snapshot_create_detailed(&conn, &name, &config).unwrap();
            assert_eq!((out.version, out.minted), (1, false), "{stage}");
        }
        // A changed source still makes a new version, above every row.
        std::fs::write(&file, b"changed again").unwrap();
        assert!(classify(&conn, &unit, &[]).unwrap().is_some());
        let out = crate::staging::snapshot_create_detailed(&conn, &name, &config).unwrap();
        assert_eq!((out.version, out.minted), (3, true));
    }

    /// Review 15 Q19 (B6-2, ADR-0012 item 365): folder paths are content.
    /// A removed empty folder, or one an exclude pattern prunes, makes the
    /// unit dirty and `snapshot create` mints a new version (before, stage
    /// create refused "source entry missing" and snapshot create minted
    /// nothing, forever); an added empty folder does too. A folder whose
    /// files change is judged by its files, never by its own mtime.
    #[test]
    fn an_added_or_removed_folder_makes_a_new_version() {
        let conn = db::open_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        std::fs::create_dir(tmp.path().join("empty")).unwrap();
        std::fs::create_dir_all(tmp.path().join("node_modules/pkg")).unwrap();
        std::fs::write(tmp.path().join("node_modules/pkg/i.js"), b"x").unwrap();
        std::fs::create_dir(tmp.path().join("full")).unwrap();
        std::fs::write(tmp.path().join("full/a.txt"), b"a").unwrap();
        let unit_id = seed_unit(&conn, tmp.path());
        let name: String = conn
            .query_row(
                "SELECT name FROM units WHERE id = ?1",
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        let config = Config {
            defaults: crate::config::DefaultsConfig {
                global_excludes: vec!["node_modules/".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let excludes = config.defaults.global_excludes.clone();
        let current = |conn: &Connection| {
            conn.execute("UPDATE snapshots SET status = 'current'", [])
                .unwrap();
        };
        crate::staging::snapshot_create(&conn, &name, &config).unwrap();
        current(&conn);
        let unit = crate::db::queries::get_unit_by_name(&conn, &name)
            .unwrap()
            .unwrap();
        assert!(
            classify(&conn, &unit, &excludes).unwrap().is_none(),
            "clean"
        );
        // A file added to a folder moves the folder's mtime: only the file is a change.
        std::fs::write(tmp.path().join("full/b.txt"), b"b").unwrap();
        let p = classify(&conn, &unit, &excludes).unwrap().expect("dirty");
        assert_eq!(p.changes.added, ["full/b.txt"]);
        assert!(p.changes.modified.is_empty(), "{:?}", p.changes);
        std::fs::remove_file(tmp.path().join("full/b.txt")).unwrap();

        for (step, change) in [("removed", "empty"), ("pruned removed", "node_modules")] {
            std::fs::remove_dir_all(tmp.path().join(change)).unwrap();
            let p = classify(&conn, &unit, &excludes)
                .unwrap()
                .unwrap_or_else(|| panic!("{step}: a removed folder is a change"));
            assert_eq!(p.changes.removed, [change], "{step}");
            let out = crate::staging::snapshot_create_detailed(&conn, &name, &config).unwrap();
            assert!(out.minted, "{step}: a new version");
            current(&conn);
        }
        std::fs::create_dir(tmp.path().join("2027")).unwrap();
        let p = classify(&conn, &unit, &excludes)
            .unwrap()
            .expect("an added empty folder is a change");
        assert_eq!(p.changes.added, ["2027"]);
        let out = crate::staging::snapshot_create_detailed(&conn, &name, &config).unwrap();
        assert!(out.minted);
    }
}
