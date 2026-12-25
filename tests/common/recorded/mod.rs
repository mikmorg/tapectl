//! The recorded tapes' checks, shared by `tests/recorded_tape.rs` (`recorded-2.0.0`, the tape
//! tapectl 2.0.0 wrote) and `tests/recorded_tape_2_2_0.rs` (`recorded-2.2.0`, the post-quantum
//! tape tapectl 2.2.0 wrote, ADR-0012 item 336) and `tests/recorded_tape_2_5_0.rs`
//! (`recorded-2.5.0`, two tapes with one unit across them, item 371): every check here runs against each fixture,
//! named by a [`Fixture`], and each test file names its tests itself so that a gate leg or a CI
//! filter can name them. What each tape holds, what the checks prove and the rule that neither
//! fixture is ever re-recorded are in those files' module docs and each fixture's README.md.
//!
//! A crate that declares this module declares `heir` (`common/heir/mod.rs`) beside it.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use tapectl::config::{Config, TapectlPaths};
use tapectl::crypto::keys::KeyFile;
use tapectl::db;
use tapectl::store::{MemStore, Tier};
use tapectl::tape::contact::{ContactSite, Medium, Operation};
use tapectl::volume::rebuild;
use tapectl::volume::restore::{restore, RestoreDrive, RestoreOptions, RestoreRequest};
use tapectl::volume::verify::volume_verify_with_store;

use crate::heir::Heir;

/// The block the tape was written and read at (File 1's recipe: `mt setblk 524288`).
pub const BLOCK: usize = 524_288;

/// One recorded tape: its fixture directory's name and the tapectl version that wrote it.
pub struct Fixture {
    /// The directory under `tests/fixtures/`, e.g. `recorded-2.0.0`.
    pub name: &'static str,
    /// The tapectl version RECORDED.md names, e.g. `2.0.0`.
    pub tapectl_version: &'static str,
    /// The slices this tape holds of a unit that ends on another tape
    /// (EXPECTED's `spanning_unit`); 0 where every unit is whole.
    pub spanning_slices: usize,
    /// Whether the tape states when a version was taken, what it left out
    /// and which tapectl staged it (from 2.5.0).
    pub states_facts: bool,
}

/// The tape tapectl 2.0.0 wrote (#552): X25519 keys, `requires = []`.
pub const V2_0_0: Fixture = Fixture {
    name: "recorded-2.0.0",
    tapectl_version: "2.0.0",
    spanning_slices: 0,
    states_facts: false,
};

/// The tape tapectl 2.2.0 wrote (ADR-0012 item 336): post-quantum keys,
/// `requires = ["mlkem768x25519"]`.
pub const V2_2_0: Fixture = Fixture {
    name: "recorded-2.2.0",
    tapectl_version: "2.2.0",
    spanning_slices: 0,
    states_facts: false,
};

/// The first of the two tapes tapectl 2.5.0 wrote (ADR-0012 item 371); the
/// second is in `tape-2/`.
pub const V2_5_0: Fixture = Fixture {
    name: "recorded-2.5.0",
    tapectl_version: "2.5.0",
    spanning_slices: 2,
    states_facts: true,
};

impl Fixture {
    pub fn dir(&self) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(self.name)
    }
}

#[derive(Deserialize)]
pub struct Expected {
    pub tape: TapeE,
    pub unit: Vec<UnitE>,
    /// A unit that starts on this tape and ends on the next.
    #[serde(default)]
    pub spanning_unit: Vec<UnitE>,
}

#[derive(Deserialize)]
pub struct TapeE {
    pub label: String,
    pub tenants: Vec<String>,
}

#[derive(Deserialize)]
pub struct UnitE {
    pub name: String,
    pub tenant: String,
    pub version: i64,
    pub compression: String,
    pub root_mode: u32,
    pub path: Vec<PathE>,
}

#[derive(Deserialize)]
pub struct PathE {
    pub path: String,
    pub kind: String,
    pub size: u64,
    pub sha256: Option<String>,
    pub target: Option<String>,
    pub hardlink_of: Option<String>,
}

pub fn expected(f: &Fixture) -> Expected {
    let p = f.dir().join("EXPECTED.toml");
    let text = fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    toml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Every tape file of the fixture, in order, as recorded.
pub fn tape_files(f: &Fixture) -> Vec<Vec<u8>> {
    tape_files_in(&f.dir())
}

/// Every tape file in `dir`, in order, as recorded.
pub fn tape_files_in(dir: &Path) -> Vec<Vec<u8>> {
    let mut files = Vec::new();
    loop {
        let p = dir.join(format!("file-{:03}", files.len()));
        if !p.exists() {
            break;
        }
        let bytes = fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert!(
            !bytes.is_empty() && bytes.len().is_multiple_of(BLOCK),
            "{}: a tape file as the heir reads it is whole {BLOCK}-byte blocks, not {} bytes",
            p.display(),
            bytes.len()
        );
        files.push(bytes);
    }
    assert!(
        files.len() >= 5,
        "{}: the recorded tape's files are missing (found {})",
        dir.display(),
        files.len()
    );
    files
}

/// The fixture's tape files in a store, as a drive at the beginning of the medium.
pub fn store(f: &Fixture) -> MemStore {
    store_of(tape_files(f))
}

/// `files` in a store, as a drive at the beginning of the medium.
pub fn store_of(files: Vec<Vec<u8>>) -> MemStore {
    let mut store = MemStore::new(BLOCK);
    store.syncs = vec![true; files.len()];
    store.files = files;
    store
}

pub fn key_path(f: &Fixture, name: &str) -> PathBuf {
    let p = f.dir().join("keys").join(format!("{name}.key"));
    assert!(p.is_file(), "{}: the fixture's key is missing", p.display());
    p
}

pub fn key_file(f: &Fixture, name: &str) -> KeyFile {
    KeyFile::read(&key_path(f, name))
        .unwrap_or_else(|e| panic!("{}: {e}", key_path(f, name).display()))
}

/// A fresh home with an open catalog.
pub struct Home {
    pub _tmp: tempfile::TempDir,
    pub paths: TapectlPaths,
    pub config: Config,
    pub conn: rusqlite::Connection,
}

pub fn fresh_home() -> Home {
    let tmp = tempfile::tempdir().unwrap();
    let paths = TapectlPaths::new(tmp.path().join("home"));
    paths.ensure_dirs().unwrap();
    let conn = db::open(&paths.db_file).unwrap();
    let mut config = Config::default();
    let staging = tmp.path().join("staging");
    fs::create_dir_all(&staging).unwrap();
    config.staging.directory = staging.to_string_lossy().into_owned();
    Home {
        _tmp: tmp,
        paths,
        config,
        conn,
    }
}

/// The catalog rebuilt from the recorded tape with the operator's key, as `catalog rebuild`
/// does it, over the fixture's files.
pub fn rebuilt(f: &Fixture) -> (Home, MemStore, rebuild::RebuildReport) {
    let home = fresh_home();
    let mut tape = store(f);
    let report = rebuild_tape(&home, &mut tape, f, &expected(f).tape.label);
    (home, tape, report)
}

/// `catalog rebuild` of the tape `label` in `tape`, with `f`'s operator key,
/// into `home`.
pub fn rebuild_tape(
    home: &Home,
    tape: &mut MemStore,
    f: &Fixture,
    label: &str,
) -> rebuild::RebuildReport {
    let identities = KeyFile::all_identities(&[key_file(f, "operator")]);
    let scratch = tempfile::tempdir().unwrap();
    rebuild::rebuild_from_store(
        &home.conn,
        tape,
        &identities,
        Some(label),
        "recovered",
        Some("recorded"),
        scratch.path(),
        f.name,
        ContactSite::new(
            &home.config,
            Operation::CatalogRebuild,
            f.name,
            Medium::NoBackend,
        ),
    )
    .unwrap_or_else(|e| {
        panic!(
            "{}: catalog rebuild from the recorded tape {label} failed: {e}",
            f.dir().display()
        )
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// Every entry under `root` (not the root itself): relative path, as lstat sees it.
pub fn walk(root: &Path) -> BTreeMap<String, PathBuf> {
    fn go(base: &Path, dir: &Path, out: &mut BTreeMap<String, PathBuf>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p
                .strip_prefix(base)
                .unwrap()
                .to_str()
                .expect("a restored name is UTF-8 here")
                .to_string();
            out.insert(rel, p.clone());
            if fs::symlink_metadata(&p).unwrap().is_dir() {
                go(base, &p, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    go(root, root, &mut out);
    out
}

/// What a restore of `unit` into `dir` must hold: every path with its recorded kind, size,
/// sha256 and target, a hard link's second name the same inode as the first, and the
/// root's mode. `what` names the source of the restore in a failure.
pub fn assert_unit_restored(f: &Fixture, unit: &UnitE, dir: &Path, what: &str) {
    let fixture = f.dir().join("EXPECTED.toml");
    // Every entry, the unit's `.tapectl-unit.toml` (a member of the tape) among them.
    let on_disk = walk(dir);
    assert!(
        !on_disk.contains_key(".tapectl-damaged-files.txt"),
        "{} ({what}): unit {} came back with a damaged-files list",
        fixture.display(),
        unit.name
    );
    let want: Vec<&str> = unit.path.iter().map(|p| p.path.as_str()).collect();
    let got: Vec<&str> = on_disk.keys().map(String::as_str).collect();
    let mut want_sorted = want.clone();
    want_sorted.sort_unstable();
    assert_eq!(
        got,
        want_sorted,
        "{} ({what}): unit {} restored the wrong set of paths",
        fixture.display(),
        unit.name
    );
    for e in &unit.path {
        let p = &on_disk[&e.path];
        let meta = fs::symlink_metadata(p).unwrap();
        let ctx = format!("{} ({what}): {} {}", fixture.display(), unit.name, e.path);
        match e.kind.as_str() {
            "dir" => assert!(meta.is_dir(), "{ctx}: expected a folder"),
            "symlink" => {
                assert!(
                    meta.file_type().is_symlink(),
                    "{ctx}: expected a symbolic link"
                );
                let target = fs::read_link(p).unwrap();
                assert_eq!(
                    Some(target.to_str().unwrap()),
                    e.target.as_deref(),
                    "{ctx}: link target"
                );
            }
            "file" => {
                assert!(meta.is_file(), "{ctx}: expected a regular file");
                assert_eq!(meta.len(), e.size, "{ctx}: size");
                let bytes = fs::read(p).unwrap();
                assert_eq!(
                    Some(sha256_hex(&bytes).as_str()),
                    e.sha256.as_deref(),
                    "{ctx}: sha256"
                );
                if let Some(first) = &e.hardlink_of {
                    let other = fs::symlink_metadata(&on_disk[first]).unwrap();
                    assert_eq!(
                        (meta.dev(), meta.ino()),
                        (other.dev(), other.ino()),
                        "{ctx}: a hard link of {first}"
                    );
                }
            }
            other => panic!("{ctx}: EXPECTED.toml names the kind {other:?}"),
        }
    }
    let root = fs::symlink_metadata(dir).unwrap();
    assert_eq!(
        root.permissions().mode() & 0o7777,
        unit.root_mode,
        "{} ({what}): unit {}'s root mode",
        fixture.display(),
        unit.name
    );
}

/// A unit's rebuilt file rows at `version`: path -> (kind name, size, sha256 hex).
pub fn file_rows(
    conn: &rusqlite::Connection,
    unit: &str,
    version: i64,
) -> BTreeMap<String, (String, u64, Option<String>)> {
    let mut stmt = conn
        .prepare(
            "SELECT p.path, fv.kind, fv.size_bytes, fv.sha256
               FROM file_versions fv
               JOIN paths p ON p.id = fv.path_id
               JOIN snapshots s ON s.id = fv.snapshot_id
               JOIN units u ON u.id = s.unit_id
              WHERE u.name = ?1 AND s.version = ?2",
        )
        .unwrap();
    stmt.query_map(rusqlite::params![unit, version], |r| {
        let kind: i64 = r.get(1)?;
        let sha: Option<Vec<u8>> = r.get(3)?;
        Ok((
            r.get::<_, String>(0)?,
            (
                tapectl::db::files::FileKind::from_code(kind)
                    .unwrap()
                    .as_str()
                    .to_string(),
                r.get::<_, i64>(2)? as u64,
                sha.map(|b| b.iter().map(|x| format!("{x:02x}")).collect()),
            ),
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

pub fn key_name_of(f: &Fixture, tenant: &str) -> &'static str {
    match tenant {
        "rec-alpha" => "tenant-alpha",
        "rec-bravo" => "tenant-bravo",
        other => panic!("{}: no key for tenant {other}", f.dir().display()),
    }
}

// ---- the fixture itself ----

/// The fixture says what made it: the tapectl, the GNU tar (the test names it), the drive.
pub fn recorded_md_names_the_tar_that_made_the_tape(f: &Fixture) {
    let p = f.dir().join("RECORDED.md");
    let text = fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let tar = text
        .lines()
        .find_map(|l| l.strip_prefix("- GNU tar that made the tape: "))
        .unwrap_or_else(|| panic!("{}: no tar version line", p.display()));
    assert!(
        tar.starts_with("tar (GNU tar) "),
        "{}: the tar that made the tape is not GNU tar: {tar}",
        p.display()
    );
    eprintln!("the recorded tape was made with {tar}");
    let tapectl = format!("- tapectl: tapectl {}", f.tapectl_version);
    for need in [tapectl.as_str(), "- drive: ", "- command line: "] {
        assert!(
            text.lines().any(|l| l.starts_with(need)),
            "{}: no line {need:?}",
            p.display()
        );
    }
}

// ---- tapectl reads it ----

/// `catalog rebuild` from the tape gives the catalog EXPECTED describes: the volume, the
/// tenants, every unit under its tenant at its version and with its compression, and each
/// unit's file rows (every path with its kind, size and sha256, and no other).
pub fn catalog_rebuild_from_the_recorded_tape_matches_expected(f: &Fixture) {
    let want = expected(f);
    let (home, _tape, report) = rebuilt(f);
    let ctx = f.dir().display().to_string();
    assert_eq!(report.label, want.tape.label, "{ctx}");
    assert_eq!(
        report.units,
        want.unit.len() + want.spanning_unit.len(),
        "{ctx}: units rebuilt"
    );
    assert_eq!(
        report.positions,
        // the slices the tape holds: three, one, one, and a range's
        5 + f.spanning_slices,
        "{ctx}: slice positions rebuilt"
    );

    // Tenants: the two the tape names, and no others.
    let tenants: Vec<String> = home
        .conn
        .prepare("SELECT name FROM tenants ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut names = want.tape.tenants.clone();
    names.sort();
    assert_eq!(tenants, names, "{ctx}: the tenants rebuilt");

    // Units: each under its tenant, at its version.
    for u in &want.unit {
        let (tenant, version): (String, i64) = home
            .conn
            .query_row(
                "SELECT t.name, MAX(s.version) FROM units u
                   JOIN tenants t ON t.id = u.tenant_id
                   JOIN snapshots s ON s.unit_id = u.id
                  WHERE u.name = ?1",
                [&u.name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or_else(|e| panic!("{ctx}: unit {} not rebuilt: {e}", u.name));
        assert_eq!(tenant, u.tenant, "{ctx}: unit {}'s tenant", u.name);
        assert_eq!(version, u.version, "{ctx}: unit {}'s version", u.name);
        let compression: Option<String> = home
            .conn
            .query_row(
                "SELECT ss.compression FROM stage_sets ss
                   JOIN snapshots s ON s.id = ss.snapshot_id
                   JOIN units u ON u.id = s.unit_id
                  WHERE u.name = ?1 AND s.version = ?2",
                rusqlite::params![&u.name, u.version],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("{ctx}: unit {}'s stage set not rebuilt: {e}", u.name));
        // A tape written before 2.5.0 does not say when the
        // version was taken, what it left out, or when and by which tapectl
        // it was staged, so none of it is recorded; above all, not the day
        // of this rebuild. (That it reads at all, its `catalog.db` having
        // none of those columns, is the rebuild above.)
        let said: String = home
            .conn
            .query_row(
                "SELECT quote(s.taken_at) || quote(s.left_out_recorded) || quote(ss.staged_at)
                        || quote(ss.tapectl_version) || quote(ss.tar_command)
                        || quote(ss.decrypt_proof)
                        || (SELECT COUNT(*) FROM snapshot_left_out)
                   FROM stage_sets ss
                   JOIN snapshots s ON s.id = ss.snapshot_id
                   JOIN units u ON u.id = s.unit_id
                  WHERE u.name = ?1 AND s.version = ?2",
                rusqlite::params![&u.name, u.version],
                |r| r.get(0),
            )
            .unwrap();
        if f.states_facts {
            assert!(
                !said.contains("NULL") && said.contains(&format!("'{}'", f.tapectl_version)),
                "{ctx}: unit {}: a fact its tape states is not rebuilt: {said}",
                u.name
            );
        } else {
            assert_eq!(
                said, "NULL0NULLNULLNULLNULL0",
                "{ctx}: unit {}: a fact its tape does not state",
                u.name
            );
        }
        let rows = file_rows(&home.conn, &u.name, u.version);
        let want_rows: BTreeMap<String, (String, u64, Option<String>)> = u
            .path
            .iter()
            .map(|e| {
                let kind = match e.kind.as_str() {
                    "file" => "regular",
                    other => other,
                };
                (e.path.clone(), (kind.to_string(), e.size, e.sha256.clone()))
            })
            .collect();
        assert_eq!(
            rows.keys().collect::<Vec<_>>(),
            want_rows.keys().collect::<Vec<_>>(),
            "{ctx}: unit {}'s rebuilt file rows name other paths than EXPECTED",
            u.name
        );
        for (path, got) in &rows {
            assert_eq!(got, &want_rows[path], "{ctx}: unit {} row {path}", u.name);
        }
        assert_eq!(
            compression.as_deref().unwrap_or("none"),
            u.compression,
            "{ctx}: unit {}'s compression",
            u.name
        );
    }
}

/// `restore unit` of every unit, over the fixture's files with the catalog rebuilt from them,
/// gives every path with its recorded kind, size and sha256, and the root's mode.
pub fn restore_unit_of_every_recorded_unit_gives_what_expected_says(f: &Fixture) {
    let want = expected(f);
    let (home, mut tape, _report) = rebuilt(f);
    for u in &want.unit {
        let dest = tempfile::tempdir().unwrap();
        let dir = dest.path().join(&u.name);
        fs::create_dir_all(&dir).unwrap();
        let options = RestoreOptions {
            keys: vec![key_file(f, key_name_of(f, &u.tenant))],
            ..RestoreOptions::default()
        };
        let report = restore(
            &home.conn,
            &home.paths,
            &home.config,
            &RestoreRequest {
                from: Some(&want.tape.label),
                version: Some(u.version),
                options,
                ..RestoreRequest::unit(&u.name, &dir.to_string_lossy())
            },
            RestoreDrive::over("memstore", &mut tape),
        )
        .unwrap_or_else(|e| panic!("{}: restore unit {} failed: {e}", f.dir().display(), u.name));
        assert!(
            report.success,
            "{}: restore unit {} did not succeed: {:?}",
            f.dir().display(),
            u.name,
            report.tar_said
        );
        assert_unit_restored(f, u, &dir, "tapectl restore unit");
    }
}

/// `restore file` of a nested file and of the hard link's second name, over the fixture's files:
/// each comes back as a regular file with its recorded size and sha256.
pub fn restore_file_of_one_recorded_file_gives_what_expected_says(f: &Fixture) {
    let want = expected(f);
    let (home, mut tape, _report) = rebuilt(f);
    let u = want.unit.iter().find(|u| u.name == "alpha-main").unwrap();
    for name in ["docs/deep/er/leaf.txt", "hard-b.txt"] {
        let e = u.path.iter().find(|e| e.path == name).unwrap();
        let dest = tempfile::tempdir().unwrap();
        let options = RestoreOptions {
            keys: vec![key_file(f, key_name_of(f, &u.tenant))],
            ..RestoreOptions::default()
        };
        let report = restore(
            &home.conn,
            &home.paths,
            &home.config,
            &RestoreRequest {
                from: Some(&want.tape.label),
                version: Some(u.version),
                options,
                ..RestoreRequest::file(&u.name, name, &dest.path().to_string_lossy())
            },
            RestoreDrive::over("memstore", &mut tape),
        )
        .unwrap_or_else(|er| panic!("{}: restore file {name} failed: {er}", f.dir().display()));
        assert!(report.success, "{}: restore file {name}", f.dir().display());
        // `restore file` places the last component directly in the destination.
        let got = dest.path().join(name.rsplit('/').next().unwrap());
        let ctx = format!("{} (restore file): {name}", f.dir().display());
        let meta = fs::symlink_metadata(&got).unwrap_or_else(|er| panic!("{ctx}: {er}"));
        assert!(meta.is_file(), "{ctx}: expected a regular file");
        assert_eq!(meta.len(), e.size, "{ctx}: size");
        assert_eq!(
            Some(sha256_hex(&fs::read(&got).unwrap()).as_str()),
            e.sha256.as_deref(),
            "{ctx}: sha256"
        );
    }
}

/// `volume verify` (the full tier) passes on the recorded tape: every file reads and matches.
pub fn volume_verify_passes_on_the_recorded_tape(f: &Fixture) {
    let want = expected(f);
    let (home, mut tape, _report) = rebuilt(f);
    let volume_id: i64 = home
        .conn
        .query_row(
            "SELECT id FROM volumes WHERE label = ?1",
            [&want.tape.label],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("{}: the volume was not rebuilt: {e}", f.dir().display()));
    let report = volume_verify_with_store(
        &home.conn,
        &mut tape,
        &want.tape.label,
        volume_id,
        BLOCK,
        Tier::Integrity,
        ContactSite::new(
            &home.config,
            Operation::VolumeVerify,
            f.name,
            Medium::NoBackend,
        ),
    )
    .unwrap_or_else(|e| panic!("{}: volume verify failed: {e}", f.dir().display()));
    assert_eq!(
        report.failed,
        0,
        "{}: volume verify found mismatches: {:?}",
        f.dir().display(),
        report.mismatches
    );
    assert!(
        report.checked > 0 && report.passed == report.checked,
        "{}: verify checked {} and passed {}",
        f.dir().display(),
        report.checked,
        report.passed
    );
}

// ---- the heir reads it ----

/// The fixture's four keys, by the names the harness files them under.
pub fn recorded_keys(f: &Fixture) -> Vec<(&'static str, PathBuf)> {
    ["tenant-alpha", "tenant-bravo", "operator", "escrow"]
        .iter()
        .map(|n| (*n, key_path(f, n)))
        .collect()
}

/// `script`, run under the heir harness with the fixture's tape files served as `FAKE_FILES`,
/// restores every unit; each result is checked against EXPECTED as tapectl's restore is.
/// `what` names the script in a failure.
pub fn script_restores_every_recorded_unit(
    f: &Fixture,
    files: &[Vec<u8>],
    script: &[u8],
    what: &str,
) {
    let want = expected(f);
    let keys = recorded_keys(f);
    let key_refs: Vec<(&'static str, &Path)> =
        keys.iter().map(|(n, p)| (*n, p.as_path())).collect();
    let h = Heir::recorded(files, script, &want.tape.label, &key_refs);
    for u in &want.unit {
        let dest = h.dest(&format!("out-{}", u.name));
        let key = h.keys[key_name_of(f, &u.tenant)]
            .to_string_lossy()
            .into_owned();
        let out = h.run(&[
            "--restore",
            "--key",
            &key,
            "--to",
            dest.to_str().unwrap(),
            "--unit",
            &u.name,
        ]);
        assert_eq!(
            out.code,
            0,
            "{}: {what} failed for {}: {}",
            f.dir().display(),
            u.name,
            out.all()
        );
        assert_unit_restored(f, u, &dest, what);
    }
}

/// The tape's OWN RESTORE.sh (File 2 of the fixture, not the tree's), run under the heir
/// harness with the fixture's tape files served as `FAKE_FILES`, restores every unit; the
/// result is checked against EXPECTED as tapectl's restore is.
pub fn the_recorded_tapes_own_restore_sh_restores_every_unit(f: &Fixture) {
    let files = tape_files(f);
    let script_file = f.dir().join("file-002");
    // The script as the heir reads it: the padding after its last byte is zeros.
    let mut script = files[2].clone();
    while script.last() == Some(&0) {
        script.pop();
    }
    assert!(
        script.starts_with(b"#!"),
        "{}: File 2 of the recorded tape is not the script",
        script_file.display()
    );
    script_restores_every_recorded_unit(f, &files, &script, "the tape's own RESTORE.sh");
}

/// The TREE's RESTORE.sh (`src/volume/heir/RESTORE.sh`, the bytes this build writes as File 2
/// of a new tape), run on the recorded tape's files, restores every unit, checked against
/// EXPECTED exactly as the tape's own script's result is (ADR-0012 item 317).
///
/// WHAT IT HOLDS. File 1 tells the heir that one copy of RESTORE.sh serves every tape. So
/// every later RESTORE.sh must read every older Layout 3 tape, and this tape's own script
/// is an older one: a change to the tree's script that cannot restore this tape has broken
/// that promise, whatever the script's own tests say.
pub fn the_trees_restore_sh_restores_every_unit_of_the_recorded_tape(f: &Fixture) {
    let files = tape_files(f);
    let script = tapectl::volume::heir::RESTORE_SH.as_bytes();
    let mut on_tape = files[2].clone();
    while on_tape.last() == Some(&0) {
        on_tape.pop();
    }
    if on_tape == script {
        eprintln!("the tree's RESTORE.sh is still the recorded tape's own");
    } else {
        eprintln!("the tree's RESTORE.sh is a later one than the recorded tape's own");
    }
    script_restores_every_recorded_unit(f, &files, script, "the tree's RESTORE.sh");
}
