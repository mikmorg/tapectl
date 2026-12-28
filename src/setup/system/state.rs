//! [`ArchiveState`]: what the service user's side reports of the archive, as
//! one JSON document, and [`collect`], which gathers it
//! (`docs/design/v2.6-install-plan.md` 6.1).
//!
//! **Side: the document is both sides', the collector is the service
//! user's.** `tapectl setup-service state` runs [`collect`] as the service
//! user and prints the document; the operator's process reads it with
//! [`ArchiveState::from_json`] and knows the archive by nothing else. Code
//! that runs as the operator never calls [`collect`].
//!
//! What [`collect`] promises:
//!
//! - **It changes nothing.** No file or folder is made, not even SQLite's
//!   `-wal` and `-shm`, and a catalog is never migrated: an older one is
//!   reported by its schema version ([`CatalogState::Older`]).
//! - **It always answers.** A host with no config, no catalog or a broken
//!   one is a document that says so, never an error.
//! - **It holds no secret.** Of a key it says only whether there is one, and
//!   of the escrow key its public half.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::config::{Config, TapectlPaths};

/// The mark in the state folder that says an escrow secret was, or was about
/// to be, shown and no one has said it is on paper (plan 5.2 step 5).
pub const ESCROW_MARK: &str = "escrow-not-confirmed";

/// The folder of rehearsal records in the state folder (plan 8).
pub const REHEARSALS_DIR: &str = "rehearsals";

/// The tools looked for on the service user's `PATH`
/// ([`ArchiveState::tools`]). Whether one that is missing matters is the
/// tools step's to say. Every tool `first-run.sh`'s step 2 looked for is here
/// (ADR-0012 items 341 and 364).
pub const SERVICE_TOOLS: [&str; 18] = [
    "tar",
    "gzip",
    "xz",
    "zstd",
    "mt",
    "mtx",
    "sg_raw",
    "sg_read_attr",
    "sg_logs",
    "sg_inq",
    "sg_modes",
    "sg_wr_mode",
    "setfacl",
    "getfacl",
    "setfattr",
    "getfattr",
    "lsscsi",
    "python3",
];

/// Everything the operator's process knows about the archive. Every part is
/// optional or empty: [`ArchiveState::default`] is a host with nothing on it.
///
/// A key an older program did not write reads as its empty value, so the two
/// halves of an upgrade can talk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchiveState {
    /// The version of the program that answered (`2.6.0`).
    pub program_version: String,
    /// `config.toml`: absent, one that does not load, or what it says.
    pub config: ConfigState,
    /// The config's `[paths]` table as written; `None` when the file has
    /// none, is absent, or is not TOML. Read even from a config that does
    /// not load.
    pub paths: Option<PathsFacts>,
    /// Whether the state folder this program would use is there. `false`
    /// beside a config that names one is "is its filesystem mounted?",
    /// never a folder to make (plan 3.3; the ledger's G1).
    pub state_dir_exists: bool,
    /// The catalog's file: absent, unreadable, or its schema.
    pub catalog: CatalogState,
    /// Whether the keys folder holds anything while [`ArchiveState::catalog`]
    /// is absent: an archive whose catalog is lost, not a new one, by the rule
    /// `init` refuses by ([`crate::startup::refuse_a_lost_catalog`]).
    pub keys_without_catalog: bool,
    /// What the catalog holds; `None` when there is none to read (absent,
    /// unreadable, or newer than this program).
    pub archive: Option<CatalogFacts>,
    /// Whether the mark [`ESCROW_MARK`] is there.
    pub escrow_not_confirmed: bool,
    /// The newest Heir Kit in the default kit folder. A host that names
    /// another (`--kit-out`) asks `setup-service probe-kit DIR`
    /// ([`super::service::probe_kit`]): the state is read before the answers
    /// are settled, so it cannot know the folder.
    pub heir_kit: Option<HeirKitFacts>,
    /// This build's green rehearsal on this host; `None` when it has none
    /// (a record that names another host does not count, plan 8).
    pub rehearsal: Option<RehearsalRecord>,
    /// The text of the record a finished upgrade to this version left
    /// (`<state>/upgrade-<version>`, plan 7.1).
    pub upgrade_record: Option<String>,
    /// The copies of the catalog that opens which changed its schema left
    /// beside it ([`schema_copy_file`]), oldest schema first.
    pub schema_copies: Vec<SchemaCopy>,
    /// The text of `/etc/tapectl/upgrade-pending`, the mark of an upgrade no
    /// one has finished (plan 7.1); `None` only when it is not there. While
    /// it is there the scheduled jobs are off, so a mark that cannot be read
    /// is `Some` too, and empty.
    pub upgrade_pending: Option<String>,
    /// The text of `/etc/tapectl/home`, the pointer an older install left
    /// (plan 5.2 step 1), told as [`ArchiveState::upgrade_pending`] is.
    pub old_pointer: Option<String>,
    /// Where each of [`SERVICE_TOOLS`] is on the service user's `PATH`; a
    /// tool that is not there has no entry.
    pub tools: BTreeMap<String, PathBuf>,
}

/// A copy of the catalog from before its schema was changed (plan 7.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaCopy {
    /// The schema the copy has: the one that was changed.
    pub schema: i64,
    /// When it was written, in seconds since 1970.
    pub written_at: i64,
}

/// `config.toml`, as the service user finds it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "is")]
pub enum ConfigState {
    /// There is no config file.
    #[default]
    Absent,
    /// There is one, and tapectl refuses it or cannot read it. The driver
    /// stops here in every mode and the file is never replaced or moved
    /// (the guarantees ledger's G4; ADR-0012 item 189).
    DoesNotLoad {
        /// The loader's words.
        why: String,
    },
    /// It loads.
    Loaded(Box<ConfigFacts>),
}

impl ConfigState {
    /// What the config says, when it loads.
    pub fn facts(&self) -> Option<&ConfigFacts> {
        match self {
            ConfigState::Loaded(facts) => Some(facts),
            ConfigState::Absent | ConfigState::DoesNotLoad { .. } => None,
        }
    }
}

/// The `[paths]` table (plan 3.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsFacts {
    /// `state`.
    pub state: Option<PathBuf>,
    /// `logs`.
    pub logs: Option<PathBuf>,
}

/// What a config that loads says, of what setup asks about. A key the file
/// leaves out has its default here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigFacts {
    /// `[staging] directory`.
    pub staging_dir: String,
    /// `[staging] jobs`.
    pub staging_jobs: usize,
    /// `[ops] group`.
    pub ops_group: Option<String>,
    /// `[tar] binary`.
    pub tar_binary: String,
    /// `[defaults] verify_interval_days`.
    pub verify_interval_days: i64,
    /// `[defaults] copies_at`; empty when no place is named.
    pub copies_at: BTreeMap<String, i64>,
    /// `[host_check] contender_processes`.
    pub contender_processes: Vec<String>,
    /// The drives, `[[backends.lto]]`.
    pub drives: Vec<DriveFacts>,
    /// The collections, `[[collections]]`.
    pub collections: Vec<CollectionFacts>,
}

/// One configured drive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriveFacts {
    /// Its name in the config.
    pub name: String,
    /// `device_tape`, as written.
    pub device: String,
    /// The generation it writes.
    pub generation: String,
    /// `post_warning_bytes`, as written; `None` when it is not set.
    pub post_warning_bytes: Option<String>,
}

/// One configured collection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectionFacts {
    /// Its name.
    pub name: String,
    /// The folder whose subfolders are its units.
    pub root: String,
    /// The tenant its units belong to.
    pub tenant: String,
    /// How deep under the root a unit folder is.
    pub unit_depth: usize,
    /// Whether its units are known by their paths (`dotfiles = false`): the
    /// service user then never writes in its root, and is given no right to.
    pub no_dotfiles: bool,
}

/// The catalog's file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "is")]
pub enum CatalogState {
    /// There is none: the archive is not initialised.
    #[default]
    Absent,
    /// There is a file and it does not read as a catalog.
    Unreadable {
        /// SQLite's words, or this program's.
        why: String,
    },
    /// This program's schema.
    Current {
        /// The schema version.
        schema: i64,
    },
    /// An older program's schema. The next ordinary command would migrate
    /// it; [`collect`] never does.
    Older {
        /// The catalog's schema version.
        schema: i64,
        /// This program's.
        latest: i64,
    },
    /// A newer program's schema: this one cannot open it.
    Newer {
        /// The catalog's schema version.
        schema: i64,
        /// This program's.
        latest: i64,
    },
}

/// What the catalog holds, of what setup asks about.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogFacts {
    /// The operator tenant's name; `None` before `init` made one.
    pub operator: Option<String>,
    /// Whether an escrow key is registered.
    pub escrow_key: bool,
    /// Its public key; `None` when there is none, and from a program that
    /// does not report it.
    pub escrow_public_key: Option<String>,
    /// The places cartridges are kept, by name.
    pub locations: Vec<LocationFacts>,
    /// The tenants that are not deleted, the operator's included, by name.
    pub tenants: Vec<String>,
    /// The tenants that are deleted, by name: a name is never given twice, so
    /// `tenant add` refuses each of these.
    pub deleted_tenants: Vec<String>,
    /// For each configured collection, how far its sync has come. A
    /// collection whose folders cannot be looked at (its disk is away, or the
    /// service user may not read them) has no entry, or fewer than there are.
    pub collection_units: BTreeMap<String, CollectionUnits>,
    /// How many volumes it records, in any condition: 0 is an archive that
    /// never had a tape (the closing step's question, the ledger's G27).
    pub volumes: u64,
    /// When the last Heir Kit was made, UTC, as the catalog spells times;
    /// `None` when none was. (The catalog does not record its version:
    /// [`ArchiveState::heir_kit`] has it.)
    pub heir_kit_made_at: Option<String>,
}

/// How far a collection's sync has come.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectionUnits {
    /// The units under its root.
    pub registered: u64,
    /// The folders `collection sync` would look at that no unit holds.
    pub unregistered: u64,
}

/// One location.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocationFacts {
    /// Its name.
    pub name: String,
    /// `shelf` or `warehouse`.
    pub kind: String,
}

/// The Heir Kit in a folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeirKitFacts {
    /// The folder.
    pub dir: PathBuf,
    /// The version of the program it carries, from that file's name
    /// (`tapectl-2.6.0`); the newest when it carries more than one.
    pub version: String,
}

/// The record a green rehearsal leaves in `<state>/rehearsals/` (plan 8), as
/// TOML. The rehearsal writes it with [`RehearsalRecord::to_text`], to
/// [`rehearsal_record_file`]; everything else reads it here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RehearsalRecord {
    /// When it passed, UTC.
    pub at: String,
    /// The test cartridge's medium serial.
    pub serial: String,
    /// The program's `--version`.
    pub version: String,
    /// The host it ran on. A record that names another host does not count.
    pub host: String,
}

impl RehearsalRecord {
    /// The record as its file holds it.
    pub fn to_text(&self) -> String {
        toml::to_string(self).expect("four strings are TOML")
    }

    /// Read a record; `None` when `text` is not one.
    pub fn from_text(text: &str) -> Option<RehearsalRecord> {
        toml::from_str(text).ok()
    }
}

/// Where the rehearsal record of the program with sha256 `program_sha256`
/// (hex) is: `<state>/rehearsals/<its first 16 digits>`.
pub fn rehearsal_record_file(state_dir: &Path, program_sha256: &str) -> PathBuf {
    let build = program_sha256.get(..16).unwrap_or(program_sha256);
    state_dir.join(REHEARSALS_DIR).join(build)
}

/// Where the record of a finished upgrade to `version` is.
pub fn upgrade_record_file(state_dir: &Path, version: &str) -> PathBuf {
    state_dir.join(format!("upgrade-{version}"))
}

/// What the name of a [`SchemaCopy`] begins with; the schema ends it.
const SCHEMA_COPY: &str = "tapectl.db.before-schema-";

/// Where the first open that changes the schema puts its copy of a catalog at
/// `schema`: `<state>/tapectl.db.before-schema-<schema>`.
pub fn schema_copy_file(state_dir: &Path, schema: i64) -> PathBuf {
    state_dir.join(format!("{SCHEMA_COPY}{schema}"))
}

/// Where the escrow mark is.
pub fn escrow_mark_file(state_dir: &Path) -> PathBuf {
    state_dir.join(ESCROW_MARK)
}

/// The document could not be read by the operator's process.
#[derive(Debug, thiserror::Error)]
#[error("what `tapectl setup-service` printed is not the document this program expects: {source}")]
pub struct NotTheDocument {
    #[from]
    source: serde_json::Error,
}

impl ArchiveState {
    /// The document as `setup-service state` prints it.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("plain data is JSON")
    }

    /// Read the document. A key this program does not know is passed over.
    pub fn from_json(text: &str) -> Result<ArchiveState, NotTheDocument> {
        Ok(serde_json::from_str(text)?)
    }
}

/// What [`collect`] is told of the process it runs in, beside the archive's
/// paths: nothing under `setup::system` reads the environment for itself.
#[derive(Debug, Clone)]
pub struct Surroundings {
    /// The running program's file, hashed to find its rehearsal record.
    pub program: PathBuf,
    /// Its version, `X.Y.Z`.
    pub version: String,
    /// This host's name, as the rehearsal record spells it.
    pub host: String,
    /// The service user's `PATH`.
    pub path_var: OsString,
    /// The folder the Heir Kit is looked for in
    /// ([`super::places::SystemPlaces::heir_kit_dir`]).
    pub heir_kit_dir: PathBuf,
    /// The mark of an unfinished upgrade
    /// ([`super::places::SystemPlaces::upgrade_pending`]).
    pub upgrade_pending: PathBuf,
    /// An older install's pointer
    /// ([`super::places::SystemPlaces::old_pointer`]).
    pub old_pointer: PathBuf,
}

/// Gather the document for the archive at `paths`. See the module's three
/// promises.
pub fn collect(paths: &TapectlPaths, around: &Surroundings) -> ArchiveState {
    let (catalog, mut archive) = read_catalog(&paths.db_file);
    if let Some(archive) = &mut archive {
        archive.collection_units = read_collection_units(paths);
    }
    ArchiveState {
        keys_without_catalog: catalog == CatalogState::Absent && crate::startup::holds_keys(paths),
        program_version: around.version.clone(),
        config: read_config(&paths.config_file),
        paths: read_paths_table(&paths.config_file),
        state_dir_exists: paths.home.is_dir(),
        catalog,
        archive,
        escrow_not_confirmed: escrow_mark_file(&paths.home).symlink_metadata().is_ok(),
        heir_kit: read_heir_kit(&around.heir_kit_dir),
        rehearsal: read_rehearsal(&paths.home, around),
        upgrade_record: std::fs::read_to_string(upgrade_record_file(&paths.home, &around.version))
            .ok(),
        schema_copies: read_schema_copies(&paths.home),
        upgrade_pending: read_mark(&around.upgrade_pending),
        old_pointer: read_mark(&around.old_pointer),
        tools: SERVICE_TOOLS
            .iter()
            .filter_map(|tool| {
                let at = crate::crypto::heir_age::find_on_path(tool, Some(&around.path_var))?;
                Some((tool.to_string(), at))
            })
            .collect(),
    }
}

/// The copies from before a schema change in `state_dir`, by their names. A
/// name whose end is no number is not one (a copy still being written).
fn read_schema_copies(state_dir: &Path) -> Vec<SchemaCopy> {
    let mut copies: Vec<SchemaCopy> = std::fs::read_dir(state_dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let schema = name.to_str()?.strip_prefix(SCHEMA_COPY)?.parse().ok()?;
            let meta = entry.metadata().ok()?;
            meta.is_file().then(|| SchemaCopy {
                schema,
                written_at: std::os::unix::fs::MetadataExt::mtime(&meta),
            })
        })
        .collect();
    copies.sort_by_key(|copy| copy.schema);
    copies
}

/// The text of a file whose being there is what counts: `None` only when it
/// is not there, and what cannot be read of one that is reads as nothing.
fn read_mark(file: &Path) -> Option<String> {
    match file.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        _ => Some(
            std::fs::read(file)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default(),
        ),
    }
}

fn read_config(file: &Path) -> ConfigState {
    match file.symlink_metadata() {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ConfigState::Absent,
        Err(e) => {
            return ConfigState::DoesNotLoad {
                why: format!("{}: {e}", file.display()),
            }
        }
    }
    // Two drives that name one node are `config check`'s to say; every step
    // but the drive's is right about such a config.
    match Config::load_tolerating_backend_ambiguity(file) {
        Err(e) => ConfigState::DoesNotLoad { why: e.to_string() },
        Ok(config) => ConfigState::Loaded(Box::new(config_facts(&config))),
    }
}

fn config_facts(config: &Config) -> ConfigFacts {
    ConfigFacts {
        staging_dir: config.staging.directory.clone(),
        staging_jobs: config.staging.jobs,
        ops_group: config.ops.as_ref().map(|ops| ops.group.clone()),
        tar_binary: config.tar.binary.clone(),
        verify_interval_days: config.defaults.verify_interval_days,
        copies_at: config.defaults.copies_at.clone(),
        contender_processes: config.host_check().contender_processes,
        drives: config
            .backends
            .lto
            .iter()
            .map(|drive| DriveFacts {
                name: drive.name.clone(),
                device: drive.device_tape.clone(),
                generation: drive.generation.clone(),
                post_warning_bytes: drive.post_warning_bytes.clone(),
            })
            .collect(),
        collections: config
            .collections
            .iter()
            .map(|collection| CollectionFacts {
                name: collection.name.clone(),
                root: collection.root.clone(),
                tenant: collection.tenant.clone(),
                unit_depth: collection.unit_depth,
                no_dotfiles: !collection.dotfiles,
            })
            .collect(),
    }
}

/// The `[paths]` table by itself, so that it is known from a config that
/// some other key keeps from loading.
fn read_paths_table(file: &Path) -> Option<PathsFacts> {
    let table: toml::Table = std::fs::read_to_string(file).ok()?.parse().ok()?;
    let paths = table.get("paths")?.as_table()?;
    let dir = |key: &str| paths.get(key)?.as_str().map(PathBuf::from);
    Some(PathsFacts {
        state: dir("state"),
        logs: dir("logs"),
    })
}

/// The catalog's file, and what it holds. The version is judged before a
/// table is read: a newer catalog's are not this program's to read.
fn read_catalog(file: &Path) -> (CatalogState, Option<CatalogFacts>) {
    let unreadable = |why: String| (CatalogState::Unreadable { why }, None);
    match file.symlink_metadata() {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (CatalogState::Absent, None),
        Err(e) => return unreadable(e.to_string()),
    }
    let read = || -> crate::error::Result<(CatalogState, Option<CatalogFacts>)> {
        let conn = open_leaving_no_trace(file)?;
        let pragma = |name: &str| -> rusqlite::Result<i64> {
            conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
        };
        let schema = pragma("user_version")?;
        if pragma("application_id")? != crate::db::APPLICATION_ID || schema < 1 {
            return Ok(unreadable(
                "it is not a catalog of tapectl 2.x (`tapectl config check` says more)".into(),
            ));
        }
        let latest = crate::db::latest_schema_version()?;
        if schema > latest {
            return Ok((CatalogState::Newer { schema, latest }, None));
        }
        let facts = catalog_facts(&conn)?;
        let state = if schema < latest {
            CatalogState::Older { schema, latest }
        } else {
            CatalogState::Current { schema }
        };
        Ok((state, Some(facts)))
    };
    read().unwrap_or_else(|e| unreadable(e.to_string()))
}

/// How far each configured collection's sync has come, by the listing
/// `collection status` uses. What cannot be told is left out and never makes
/// the catalog unreadable: an older one may lack a column this asks for.
fn read_collection_units(paths: &TapectlPaths) -> BTreeMap<String, CollectionUnits> {
    use crate::collection::{canonical_root, sync::unregistered_folders, units_under_root};
    let Ok(config) = Config::load_tolerating_backend_ambiguity(&paths.config_file) else {
        return BTreeMap::new();
    };
    if config.collections.is_empty() {
        return BTreeMap::new();
    }
    let Ok(conn) = open_leaving_no_trace(&paths.db_file) else {
        return BTreeMap::new();
    };
    config
        .collections
        .iter()
        .filter_map(|collection| {
            let root = canonical_root(collection).ok()?;
            let units = CollectionUnits {
                registered: units_under_root(&conn, &root).ok()?.len() as u64,
                unregistered: unregistered_folders(&conn, collection).ok()?.len() as u64,
            };
            Some((collection.name.clone(), units))
        })
        .collect()
}

/// Open the catalog so that nothing is made, changed or removed beside it.
///
/// With a `-wal` and a `-shm` both there, another process has the catalog
/// open or stopped with it open: an ordinary read-only open reads through
/// them and leaves them. Without both, `immutable=1` reads the main file
/// alone and makes neither. (`db import`'s dry run reads the live catalog by
/// the same rule. [`crate::db::with_read_only`] is not used: it removes
/// sidecars it finds absent at the start, which on a live catalog could be
/// ones another process made meanwhile.)
pub(crate) fn open_leaving_no_trace(file: &Path) -> rusqlite::Result<Connection> {
    use rusqlite::OpenFlags;
    let beside = |suffix: &str| {
        let mut name = file.as_os_str().to_os_string();
        name.push(suffix);
        Path::new(&name).exists()
    };
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if beside("-wal") && beside("-shm") {
        return Connection::open_with_flags(file, read_only);
    }
    let escaped = file
        .to_string_lossy()
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    Connection::open_with_flags(
        format!("file:{escaped}?immutable=1"),
        read_only | OpenFlags::SQLITE_OPEN_URI,
    )
}

fn catalog_facts(conn: &Connection) -> crate::error::Result<CatalogFacts> {
    use crate::db::queries;
    let locations = conn
        .prepare("SELECT name, kind FROM locations ORDER BY name")?
        .query_map([], |r| {
            Ok(LocationFacts {
                name: r.get(0)?,
                kind: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let (deleted, tenants): (Vec<_>, Vec<_>) = queries::list_tenants(conn, true)?
        .into_iter()
        .partition(|tenant| tenant.status == "deleted");
    let names = |tenants: Vec<crate::db::models::Tenant>| {
        let mut names: Vec<String> = tenants.into_iter().map(|tenant| tenant.name).collect();
        names.sort();
        names
    };
    let volumes: i64 = conn.query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))?;
    Ok(CatalogFacts {
        operator: queries::get_operator_tenant(conn)?.map(|tenant| tenant.name),
        escrow_key: queries::escrow_key_exists(conn)?,
        escrow_public_key: queries::escrow_public_key(conn)?,
        locations,
        tenants: names(tenants),
        deleted_tenants: names(deleted),
        // `collect` fills it in: it needs the config too.
        collection_units: BTreeMap::new(),
        volumes: volumes.unsigned_abs(),
        heir_kit_made_at: conn.query_row(
            "SELECT MAX(timestamp) FROM events WHERE action = 'escrow_kit_generated'",
            [],
            |r| r.get(0),
        )?,
    })
}

/// The kit in `dir`, known by the program every kit carries.
pub(super) fn read_heir_kit(dir: &Path) -> Option<HeirKitFacts> {
    let newest = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| kit_program_version(&entry.file_name().to_string_lossy()))
        .max()?;
    let [major, minor, patch] = newest;
    Some(HeirKitFacts {
        dir: dir.to_path_buf(),
        version: format!("{major}.{minor}.{patch}"),
    })
}

/// The version in `tapectl-X.Y.Z` or `tapectl-X.Y.Z-x86_64-linux-musl`.
fn kit_program_version(name: &str) -> Option<[u64; 3]> {
    let rest = name.strip_prefix("tapectl-")?;
    let version = rest.strip_suffix("-x86_64-linux-musl").unwrap_or(rest);
    let parts = version
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<u64>>>()?;
    parts.try_into().ok()
}

/// This build's record, when this host made it. The program is hashed only
/// when there is a record to look for: the state is read after every step.
/// `status` asks too, of the host it runs on.
pub(crate) fn read_rehearsal(state_dir: &Path, around: &Surroundings) -> Option<RehearsalRecord> {
    std::fs::read_dir(state_dir.join(REHEARSALS_DIR))
        .ok()?
        .next()?
        .ok()?;
    let program = std::fs::File::open(&around.program).ok()?;
    let mut hashing = crate::util::HashingReader::new(program);
    std::io::copy(&mut hashing, &mut std::io::sink()).ok()?;
    let file = rehearsal_record_file(state_dir, &hashing.finalize_hex());
    let record = RehearsalRecord::from_text(&std::fs::read_to_string(file).ok()?)?;
    (record.host == around.host).then_some(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A folder standing in for a host: `home` is the archive's folder.
    struct World {
        tmp: tempfile::TempDir,
    }

    impl World {
        fn new() -> World {
            World {
                tmp: tempfile::TempDir::new().unwrap(),
            }
        }

        fn paths(&self) -> TapectlPaths {
            TapectlPaths::new(self.tmp.path().join("home"))
        }

        fn around(&self) -> Surroundings {
            Surroundings {
                program: self.tmp.path().join("tapectl"),
                version: "2.6.0".into(),
                host: "testhost".into(),
                path_var: self.tmp.path().join("bin").into(),
                heir_kit_dir: self.tmp.path().join("heir-kit"),
                upgrade_pending: self.tmp.path().join("upgrade-pending"),
                old_pointer: self.tmp.path().join("home-pointer"),
            }
        }

        fn collect(&self) -> ArchiveState {
            collect(&self.paths(), &self.around())
        }

        /// The home as `init` leaves it, but for its keys: the config and
        /// the catalog. The connection is closed again.
        fn init(&self) {
            drop(crate::setup::make_home(&self.paths(), true).unwrap());
        }

        fn conn(&self) -> Connection {
            crate::db::open(&self.paths().db_file).unwrap()
        }

        /// Every path under the folder, with a file's mode, time and bytes.
        fn listing(&self) -> Vec<(PathBuf, u32, std::time::SystemTime, Vec<u8>)> {
            let mut all = Vec::new();
            let mut dirs = vec![self.tmp.path().to_path_buf()];
            while let Some(dir) = dirs.pop() {
                let meta = dir.metadata().unwrap();
                all.push((
                    dir.clone(),
                    meta.permissions().mode(),
                    meta.modified().unwrap(),
                    vec![],
                ));
                for entry in std::fs::read_dir(&dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        dirs.push(path);
                        continue;
                    }
                    let meta = path.metadata().unwrap();
                    all.push((
                        path.clone(),
                        meta.permissions().mode(),
                        meta.modified().unwrap(),
                        std::fs::read(&path).unwrap(),
                    ));
                }
            }
            all.sort();
            all
        }
    }

    #[test]
    fn a_host_with_nothing_answers_with_every_part_absent() {
        let world = World::new();
        let state = world.collect();
        assert_eq!(
            state,
            ArchiveState {
                program_version: "2.6.0".into(),
                ..ArchiveState::default()
            }
        );
        assert_eq!(state.config, ConfigState::Absent);
        assert_eq!(state.catalog, CatalogState::Absent);
        assert!(!world.paths().home.exists(), "nothing was made");
    }

    #[test]
    fn a_home_after_init_has_a_config_a_current_catalog_and_an_empty_archive() {
        let world = World::new();
        world.init();
        let state = world.collect();
        let latest = crate::db::latest_schema_version().unwrap();
        assert_eq!(state.catalog, CatalogState::Current { schema: latest });
        assert_eq!(state.archive, Some(CatalogFacts::default()));
        assert!(state.state_dir_exists);
        let config = state.config.facts().expect("the config loads");
        let home = world.paths().home;
        assert_eq!(config.staging_dir, home.join("staging").to_string_lossy());
        assert_eq!(config.tar_binary, "tar");
        assert_eq!(config.verify_interval_days, 365);
        assert_eq!(config.ops_group, None);
        assert!(config.drives.is_empty() && config.collections.is_empty());
        assert_eq!(state.paths, None, "one folder, no [paths] table");
    }

    /// The rule is `init`'s: any file in `keys/`, and one that may not be
    /// listed.
    #[test]
    fn keys_with_no_catalog_are_a_lost_catalog() {
        let world = World::new();
        world.init();
        let paths = world.paths();
        std::fs::remove_file(&paths.db_file).unwrap();
        std::fs::create_dir_all(&paths.keys_dir).unwrap();
        assert!(!world.collect().keys_without_catalog, "an empty keys/");
        std::fs::write(paths.keys_dir.join("op-primary.age.key"), "").unwrap();
        let state = world.collect();
        assert_eq!(state.catalog, CatalogState::Absent);
        assert!(state.keys_without_catalog);
    }

    #[test]
    fn a_home_in_use_names_its_tenants_places_drives_and_collections() {
        let world = World::new();
        world.init();
        {
            let conn = world.conn();
            use crate::db::queries;
            let op = queries::insert_tenant(&conn, "mikmorg", None, true).unwrap();
            queries::insert_tenant(&conn, "family", Some("keepsakes"), false).unwrap();
            queries::insert_escrow_key(&conn, op, "escrow", "fp", "age1pq1x", None).unwrap();
            conn.execute_batch(
                "INSERT INTO locations (name) VALUES ('rack'), ('offsite');
                 INSERT INTO events (entity_type, entity_id, action, timestamp)
                 VALUES ('system', 0, 'escrow_kit_generated', '2026-12-01 10:00:00');
                 INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                 VALUES ('L6-0001', 'lto', 'lto6', 1, 'retired');",
            )
            .unwrap();
        }
        let config = world.paths().config_file;
        let text = std::fs::read_to_string(&config).unwrap()
            + r#"
[ops]
group = "tapectl-ops"

[[backends.lto]]
name = "lto6"
device_tape = "/dev/tape/by-id/scsi-NONE-nst"
generation = "LTO-6"
post_warning_bytes = "99008M"

[[collections]]
name = "keepsake"
root = "/srv/keepsake"
tenant = "family"
"#;
        std::fs::write(&config, text).unwrap();

        let state = world.collect();
        let archive = state.archive.as_ref().unwrap();
        assert_eq!(archive.operator.as_deref(), Some("mikmorg"));
        assert!(archive.escrow_key);
        assert_eq!(archive.escrow_public_key.as_deref(), Some("age1pq1x"));
        assert!(!state.keys_without_catalog, "it has its catalog");
        assert_eq!(archive.tenants, ["family", "mikmorg"]);
        let places: Vec<(&str, &str)> = archive
            .locations
            .iter()
            .map(|l| (l.name.as_str(), l.kind.as_str()))
            .collect();
        assert_eq!(places, [("offsite", "shelf"), ("rack", "shelf")]);
        assert_eq!(archive.volumes, 1, "a retired volume was a tape too");
        assert_eq!(
            archive.heir_kit_made_at.as_deref(),
            Some("2026-12-01 10:00:00")
        );
        let facts = state.config.facts().unwrap();
        assert_eq!(facts.ops_group.as_deref(), Some("tapectl-ops"));
        assert_eq!(
            facts.drives,
            [DriveFacts {
                name: "lto6".into(),
                device: "/dev/tape/by-id/scsi-NONE-nst".into(),
                generation: "LTO-6".into(),
                post_warning_bytes: Some("99008M".into()),
            }]
        );
        assert_eq!(
            facts.collections,
            [CollectionFacts {
                name: "keepsake".into(),
                root: "/srv/keepsake".into(),
                tenant: "family".into(),
                unit_depth: 1,
                no_dotfiles: false,
            }]
        );
        // The operator's process reads back exactly this.
        assert_eq!(ArchiveState::from_json(&state.to_json()).unwrap(), state);
    }

    #[test]
    fn a_deleted_tenant_is_named_apart() {
        let world = World::new();
        world.init();
        {
            let conn = world.conn();
            crate::db::queries::insert_tenant(&conn, "op", None, true).unwrap();
            crate::db::queries::insert_tenant(&conn, "gone", None, false).unwrap();
            conn.execute(
                "UPDATE tenants SET status = 'deleted' WHERE name = 'gone'",
                [],
            )
            .unwrap();
        }
        let archive = world.collect().archive.unwrap();
        assert_eq!(archive.tenants, ["op"]);
        assert_eq!(archive.deleted_tenants, ["gone"]);
    }

    /// A collection that is configured and was never synced is told from one
    /// that was, and looking changes nothing.
    #[test]
    fn how_far_a_collection_s_sync_has_come_is_counted() {
        let world = World::new();
        world.init();
        crate::db::queries::insert_tenant(&world.conn(), "op", None, true).unwrap();
        let root = world.tmp.path().canonicalize().unwrap().join("photos");
        for unit in ["2024", "2025"] {
            std::fs::create_dir_all(root.join(unit)).unwrap();
        }
        let config = world.paths().config_file;
        let text = std::fs::read_to_string(&config).unwrap()
            + &format!(
                "\n[[collections]]\nname = \"photos\"\nroot = \"{}\"\ntenant = \"op\"\n\
                 \n[[collections]]\nname = \"away\"\nroot = \"/nonexistent/away\"\ntenant = \"op\"\n",
                root.display()
            );
        std::fs::write(&config, text).unwrap();
        let before = world.listing();
        let archive = world.collect().archive.unwrap();
        assert_eq!(
            archive.collection_units,
            BTreeMap::from([(
                "photos".to_string(),
                CollectionUnits {
                    registered: 0,
                    unregistered: 2
                }
            )])
        );
        assert_eq!(world.listing(), before);

        let loaded = Config::load(&config).unwrap();
        crate::collection::sync::sync_collection_with_config(
            &world.conn(),
            &loaded,
            &loaded.collections[0],
            false,
        )
        .unwrap();
        std::fs::create_dir(root.join("2026")).unwrap();
        assert_eq!(
            world.collect().archive.unwrap().collection_units["photos"],
            CollectionUnits {
                registered: 2,
                unregistered: 1
            }
        );
    }

    #[test]
    fn the_escrow_mark_is_reported_while_it_is_there() {
        let world = World::new();
        world.init();
        assert!(!world.collect().escrow_not_confirmed);
        let mark = escrow_mark_file(&world.paths().home);
        std::fs::write(&mark, "").unwrap();
        assert!(world.collect().escrow_not_confirmed);
        std::fs::remove_file(&mark).unwrap();
        assert!(!world.collect().escrow_not_confirmed);
    }

    #[test]
    fn collecting_changes_nothing_on_disk() {
        let world = World::new();
        std::fs::create_dir(world.tmp.path().join("bin")).unwrap();
        std::fs::write(world.around().program, "a program").unwrap();
        world.init();
        let before = world.listing();
        assert!(before.len() > 5, "positive control: {before:?}");
        world.collect();
        assert_eq!(world.listing(), before);
    }

    /// A command that has the catalog open keeps its newest rows in the
    /// `-wal`: they are read, and its sidecars are left as they are.
    #[test]
    fn a_catalog_in_use_is_read_with_its_newest_rows_and_left_alone() {
        let world = World::new();
        world.init();
        let conn = world.conn();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        crate::db::queries::insert_tenant(&conn, "in-the-wal", None, true).unwrap();
        let names = |world: &World| -> Vec<PathBuf> {
            world.listing().into_iter().map(|entry| entry.0).collect()
        };
        let before = names(&world);
        assert!(
            before.iter().any(|p| p.ends_with("tapectl.db-wal")),
            "positive control: {before:?}"
        );
        let archive = world.collect().archive.unwrap();
        assert_eq!(archive.operator.as_deref(), Some("in-the-wal"));
        assert_eq!(names(&world), before);
        // And the writer goes on.
        crate::db::queries::insert_tenant(&conn, "after", None, false).unwrap();
    }

    #[test]
    fn an_older_catalog_is_reported_by_its_version_and_not_migrated() {
        let world = World::new();
        world.init();
        let file = world.paths().db_file;
        let latest = crate::db::latest_schema_version().unwrap();
        let set_version = |version: i64| {
            let conn = Connection::open(&file).unwrap();
            conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
        };
        set_version(latest - 1);
        let before = std::fs::read(&file).unwrap();
        let state = world.collect();
        assert_eq!(
            state.catalog,
            CatalogState::Older {
                schema: latest - 1,
                latest
            }
        );
        assert!(state.archive.is_some(), "its tables are still read");
        assert_eq!(std::fs::read(&file).unwrap(), before);

        set_version(latest + 1);
        let state = world.collect();
        assert_eq!(
            state.catalog,
            CatalogState::Newer {
                schema: latest + 1,
                latest
            }
        );
        assert_eq!(state.archive, None);
    }

    #[test]
    fn a_file_that_is_no_catalog_is_unreadable_and_is_left() {
        let world = World::new();
        world.init();
        let file = world.paths().db_file;
        for bytes in [&b"not a database, however long this text goes on"[..], b""] {
            std::fs::write(&file, bytes).unwrap();
            let state = world.collect();
            assert!(
                matches!(state.catalog, CatalogState::Unreadable { .. }),
                "{:?}",
                state.catalog
            );
            assert_eq!(state.archive, None);
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
        }
    }

    /// The guarantees ledger's G4.
    #[test]
    fn a_config_that_does_not_load_is_a_state_of_its_own() {
        let world = World::new();
        world.init();
        let config = world.paths().config_file;
        for text in ["[defaults\n", "[no_such_table]\nx = 1\n"] {
            std::fs::write(&config, text).unwrap();
            let state = world.collect();
            let ConfigState::DoesNotLoad { why } = &state.config else {
                panic!("{:?}", state.config);
            };
            assert!(why.contains("config.toml"), "{why}");
            assert!(state.config.facts().is_none());
            assert!(
                matches!(state.catalog, CatalogState::Current { .. }),
                "the catalog is still reported"
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), text);
        }
    }

    /// Whatever else is in the file: a config that does not load still says
    /// where the archive is.
    #[test]
    fn the_paths_table_is_reported_as_written() {
        let world = World::new();
        world.init();
        let write = |text: &str| std::fs::write(world.paths().config_file, text).unwrap();
        write("[no_such_table]\n[paths]\nstate = \"/srv/meta/tapectl\"\nlogs = \"/srv/logs\"\n");
        assert_eq!(
            world.collect().paths,
            Some(PathsFacts {
                state: Some("/srv/meta/tapectl".into()),
                logs: Some("/srv/logs".into()),
            })
        );
        write("[paths]\nlogs = \"/srv/logs\"\n");
        assert_eq!(world.collect().paths.unwrap().state, None);
        write("[defaults]\n");
        assert_eq!(world.collect().paths, None);
    }

    #[test]
    fn a_rehearsal_counts_for_this_build_on_this_host_alone() {
        let world = World::new();
        world.init();
        let around = world.around();
        std::fs::write(&around.program, "this build").unwrap();
        let mut hashing = crate::util::HashingReader::new(&b"this build"[..]);
        std::io::copy(&mut hashing, &mut std::io::sink()).unwrap();
        let file = rehearsal_record_file(&world.paths().home, &hashing.finalize_hex());
        assert_eq!(file.file_name().unwrap().len(), 16);
        assert_eq!(world.collect().rehearsal, None);

        let record = RehearsalRecord {
            at: "2026-12-27 12:00:00".into(),
            serial: "EW7VWMVKF6".into(),
            version: "tapectl 2.6.0".into(),
            host: "testhost".into(),
        };
        std::fs::create_dir(file.parent().unwrap()).unwrap();
        std::fs::write(&file, record.to_text()).unwrap();
        assert_eq!(world.collect().rehearsal, Some(record.clone()));

        // Another host's record, then another build.
        let elsewhere = RehearsalRecord {
            host: "oldhost".into(),
            ..record.clone()
        };
        std::fs::write(&file, elsewhere.to_text()).unwrap();
        assert_eq!(world.collect().rehearsal, None);
        std::fs::write(&file, record.to_text()).unwrap();
        std::fs::write(&around.program, "the next build").unwrap();
        assert_eq!(world.collect().rehearsal, None);
        // A file that is no record is none.
        std::fs::write(&around.program, "this build").unwrap();
        std::fs::write(&file, "green\n").unwrap();
        assert_eq!(world.collect().rehearsal, None);
    }

    #[test]
    fn the_kit_the_upgrade_record_and_the_tools_are_found_where_they_are() {
        let world = World::new();
        world.init();
        let around = world.around();
        let kit = &around.heir_kit_dir;
        std::fs::create_dir(kit).unwrap();
        std::fs::write(kit.join("COVER.txt"), "").unwrap();
        assert_eq!(world.collect().heir_kit, None, "no program in it");
        for name in [
            "tapectl-2.9.0",
            "tapectl-2.10.0",
            "tapectl-2.10.0-x86_64-linux-musl",
            "tapectl-notes.txt",
        ] {
            std::fs::write(kit.join(name), "").unwrap();
        }
        assert_eq!(world.collect().heir_kit.unwrap().version, "2.10.0");

        std::fs::write(
            upgrade_record_file(&world.paths().home, "2.6.0"),
            "notes shown\n",
        )
        .unwrap();
        assert_eq!(
            world.collect().upgrade_record.as_deref(),
            Some("notes shown\n")
        );

        let bin = world.tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for (tool, mode) in [("mt", 0o755), ("sg_raw", 0o644)] {
            std::fs::write(bin.join(tool), "").unwrap();
            std::fs::set_permissions(bin.join(tool), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let tools = world.collect().tools;
        assert_eq!(tools, BTreeMap::from([("mt".to_string(), bin.join("mt"))]));
    }

    #[test]
    fn the_copies_from_before_a_schema_change_are_found_by_name() {
        let world = World::new();
        assert!(world.collect().schema_copies.is_empty(), "no state folder");
        let home = world.paths().home;
        std::fs::create_dir(&home).unwrap();
        for name in ["38", "9", "40.tmp", "x"] {
            std::fs::write(home.join(format!("{SCHEMA_COPY}{name}")), "").unwrap();
        }
        std::fs::create_dir(schema_copy_file(&home, 7)).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", schema_copy_file(&home, 8)).unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(schema_copy_file(&home, 38))
            .unwrap()
            .set_modified(at)
            .unwrap();
        let state = world.collect();
        let schemas: Vec<i64> = state.schema_copies.iter().map(|copy| copy.schema).collect();
        assert_eq!(schemas, [9, 38]);
        assert_eq!(state.schema_copies[1].written_at, 1_700_000_000);
        assert_eq!(ArchiveState::from_json(&state.to_json()).unwrap(), state);
    }

    #[test]
    fn the_document_reads_with_keys_missing_and_keys_unknown() {
        assert_eq!(
            ArchiveState::from_json("{}").unwrap(),
            ArchiveState::default()
        );
        let newer = r#"{"program_version": "2.7.0", "a_later_key": [1]}"#;
        assert_eq!(
            ArchiveState::from_json(newer).unwrap().program_version,
            "2.7.0"
        );
        assert!(ArchiveState::from_json("sudo: a password is required").is_err());
    }

    #[test]
    fn an_unfinished_upgrade_and_an_old_pointer_are_reported_even_unreadable() {
        let world = World::new();
        let state = world.collect();
        assert_eq!((state.upgrade_pending, state.old_pointer), (None, None));
        let around = world.around();
        std::fs::write(&around.upgrade_pending, "2.6.0 2.7.0 2027-01-02\n").unwrap();
        std::fs::write(&around.old_pointer, "/srv/archive_meta/tapectl/home\n").unwrap();
        let state = world.collect();
        assert_eq!(
            state.upgrade_pending.as_deref(),
            Some("2.6.0 2.7.0 2027-01-02\n")
        );
        assert_eq!(
            state.old_pointer.as_deref(),
            Some("/srv/archive_meta/tapectl/home\n")
        );
        assert_eq!(ArchiveState::from_json(&state.to_json()).unwrap(), state);

        // There, whatever it holds and whether or not it can be read.
        std::fs::write(&around.upgrade_pending, b"\xff").unwrap();
        assert!(world.collect().upgrade_pending.is_some());
        std::fs::write(&around.upgrade_pending, "").unwrap();
        assert_eq!(world.collect().upgrade_pending.as_deref(), Some(""));
        std::fs::remove_file(&around.upgrade_pending).unwrap();
        std::fs::create_dir(&around.upgrade_pending).unwrap();
        assert_eq!(world.collect().upgrade_pending.as_deref(), Some(""));
    }

    /// `first-run.sh`'s step 2 list (the install research, R1), which the
    /// package's `Depends` covers and a tarball host has only this for.
    #[test]
    fn every_tool_the_old_installer_checked_is_looked_for() {
        for tool in "mt sg_read_attr sg_logs sg_raw sg_modes sg_wr_mode setfacl getfacl \
                     setfattr getfattr gzip xz zstd python3 lsscsi tar"
            .split_whitespace()
        {
            assert!(SERVICE_TOOLS.contains(&tool), "{tool}");
        }
    }
}
