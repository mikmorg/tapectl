//! The answers of `setup --system`: the flags ([`SystemFlags`]), the answers
//! file ([`Answers`]), and what the two come to ([`Resolved`])
//! (`docs/design/v2.6-install-plan.md` 5.3 and 5.4).
//!
//! **Side: the operator's process.** The file is read as the operator; the
//! rest is pure.
//!
//! The rules this file holds:
//!
//! - **Flags over file over what the host already has over defaults**, key
//!   by key ([`Resolved::resolve`]; the guarantees ledger's G3, #502: a later
//!   run that names no backup folder keeps the host's, never the default),
//!   and every value through its type in [`super::values`] before the first
//!   step makes anything.
//! - **An unknown key is refused by name** ([`AnswersError::UnknownKey`];
//!   issue #506): a mistyped key is never an answer silently not given.
//! - **A file cannot carry consent** ([`AnswersError::ConsentInFile`];
//!   ADR-0012 items 188 and 320): `mint-escrow`, `no-escrow` and
//!   `rehearse-serial` are the command line's alone.
//! - **A host that recorded its answers file is not set up without it**
//!   ([`recorded_answers_rule`]; item 187, whose reason is #502: a re-run
//!   with other answers once moved the backups onto the catalog's disk).
//! - **There is no state file of answers.** What a run was told is not
//!   remembered here: a later step, and a later run, read what earlier ones
//!   left in `config.toml`, the catalog and `/etc/default/tapectl`. So each
//!   resolved value says where it came from ([`Source`]), and a step can
//!   tell an answer someone gave from a default.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::places::SystemPlaces;
use super::state::ArchiveState;
use super::values::{
    backup_outside_state, refuse_secret, ArgumentPath, BackupKeep, CheckedPath, CollectionName,
    Description, EscrowKey, Generation, LocationName, Login, Size, StagingJobs, TapePriority,
    TenantName, ValueError, VerifyIntervalDays, Word,
};

/// `--tape-nice`'s default (ADR-0012 item 58).
pub const DEFAULT_TAPE_NICE: &str = "-10";

/// `--tape-ionice`'s default.
pub const DEFAULT_TAPE_IONICE: &str = "-c2 -n0";

/// `--backup-keep`'s default: how many daily catalog copies the backup keeps
/// (`TAPECTL_BACKUP_KEEP` in `/etc/default/tapectl`, plan 3.5).
pub const DEFAULT_BACKUP_KEEP: i64 = 14;

/// The two places a host has when no one names any (plan 5.2 step 7).
pub const DEFAULT_LOCATIONS: [&str; 2] = ["home", "offsite"];

/// What `--answers` takes in place of a file to run with the built-in
/// defaults on a host that recorded an answers file.
pub const ANSWERS_NONE: &str = "none";

/// The line of `/etc/default/tapectl` that records the answers file's path.
pub const RECORDED_ANSWERS_KEY: &str = "TAPECTL_SETUP_ANSWERS";

/// The keys that are consent, with why a file may not carry each.
const CONSENT_KEYS: [(&str, &str); 3] = [
    (
        "mint-escrow",
        "the escrow identity is permanent and no command replaces it, so minting one is said on \
         the command line, by the person at it: pass --mint-escrow",
    ),
    (
        "no-escrow",
        "an archive made with no escrow key can never be given one, so going without is said \
         on the command line, by the person at it: pass --no-escrow",
    ),
    (
        "rehearse-serial",
        "the rehearsal erases the cartridge it is given, so its serial is typed, or given on \
         the command line: pass --rehearse-serial SERIAL",
    ),
];

/// The flags that are about one run, or that a list says better, with what
/// to do in place of each. A file that holds one is refused by name.
const NOT_FILE_KEYS: [(&str, &str); 4] = [
    (
        "system",
        "an answers file is read by `tapectl setup --system` alone",
    ),
    (
        "answers",
        "a file does not name another: pass --answers FILE on the command line",
    ),
    (
        "through",
        "how far a run goes is said for that run: pass --through STEP on the command line",
    ),
    (
        "collection-root",
        "write a [[collection]] table with `name` and `root` (and `tenant`, `unit-depth`)",
    ),
];

/// Every key an answers file may hold at its top level.
const KEYS: [&str; 26] = [
    "operator-login",
    "state",
    "logs",
    "operator-sudo",
    "adopt-keys-from",
    "tape-nice",
    "tape-ionice",
    "post-warning-bytes",
    "staging-jobs",
    "verify-interval-days",
    "contender-process",
    "tar",
    "kit-out",
    "rehearse-work",
    "backup-keep",
    "staging",
    "device",
    "generation",
    "operator",
    "escrow-public-key",
    "backup-dir",
    "no-timers",
    "requires-mount",
    "location",
    "tenant",
    "collection",
];

/// The keys of each table in a list, by the list's key.
const LIST_KEYS: [(&str, &[&str]); 3] = [
    ("location", &["name", "description"]),
    ("tenant", &["name", "description"]),
    ("collection", &["name", "root", "tenant", "unit-depth"]),
];

// ── The flags ────────────────────────────────────────────────────────────

/// The flags of `tapectl setup --system`, one field a flag (plan 5.3), as
/// the command line gave them: nothing here is checked yet. The command
/// line fills it; [`Resolved::resolve`] reads it.
///
/// `--system` itself has no field: this is built only when it was given.
/// The global `--yes` and `--dry-run` are [`crate::setup::Mode`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemFlags {
    /// `--answers FILE`, or `--answers none`.
    pub answers: Option<String>,
    /// `--operator-login NAME`: the login to put in `tapectl-ops` (default:
    /// the account running setup).
    pub operator_login: Option<String>,
    /// `--state DIR`: the state folder (default `/var/lib/tapectl`).
    pub state: Option<String>,
    /// `--logs DIR`: the session logs' folder (default `/var/log/tapectl`).
    pub logs: Option<String>,
    /// `--operator-sudo` (`Some(true)`) or `--no-operator-sudo`
    /// (`Some(false)`): whether operators may run tapectl as the service
    /// user without a password. It has no default: it is asked.
    pub operator_sudo: Option<bool>,
    /// `--adopt-keys-from DIR`: adopt `DIR/<name>.key` for the operator and
    /// each tenant in place of minting.
    pub adopt_keys_from: Option<String>,
    /// `--tape-nice N`: the nice value of tape commands; empty never raises.
    pub tape_nice: Option<String>,
    /// `--tape-ionice ARGS`: their ionice arguments.
    pub tape_ionice: Option<String>,
    /// `--post-warning-bytes N`: the drive's measured room past its early
    /// warning.
    pub post_warning_bytes: Option<String>,
    /// `--staging-jobs N`: `[staging] jobs`.
    pub staging_jobs: Option<i64>,
    /// `--verify-interval-days N`: `[defaults] verify_interval_days`.
    pub verify_interval_days: Option<i64>,
    /// `--contender-process NAME`, each time it was given: the whole of
    /// `[host_check] contender_processes`.
    pub contender_process: Vec<String>,
    /// `--tar PATH`: the GNU tar the writer runs, `[tar] binary`.
    pub tar: Option<String>,
    /// `--kit-out DIR`: where the Heir Kit's files go (default
    /// `/var/cache/tapectl/heir-kit`).
    pub kit_out: Option<String>,
    /// `--rehearse-serial SERIAL`: the test cartridge the rehearsal may
    /// erase. Consent: the command line's alone.
    pub rehearse_serial: Option<String>,
    /// `--rehearse-work DIR`: the rehearsal's work folder (default
    /// `/var/cache/tapectl/rehearsal`).
    pub rehearse_work: Option<String>,
    /// `--backup-keep N`: how many daily catalog copies the backup keeps
    /// (default 14).
    pub backup_keep: Option<i64>,
    /// `--no-escrow`: make the archive with no escrow key. Consent: the
    /// command line's alone.
    pub no_escrow: bool,
    /// `--through STEP`: run the steps up to and including this one, by
    /// name, then stop and say what is next.
    pub through: Option<String>,
    /// `--staging DIR`: the staging folder (default `<state>/staging`).
    pub staging: Option<String>,
    /// `--device PATH`: the drive's by-id node.
    pub device: Option<String>,
    /// `--generation GEN`: the generation the drive writes.
    pub generation: Option<String>,
    /// `--operator NAME`: the operator tenant's name (default: the
    /// operator's login).
    pub operator: Option<String>,
    /// `--escrow-public-key KEY_OR_FILE`: adopt this escrow public key.
    pub escrow_public_key: Option<String>,
    /// `--mint-escrow`: mint a new escrow identity. Consent: the command
    /// line's alone.
    pub mint_escrow: bool,
    /// `--location NAME`, each time it was given.
    pub location: Vec<String>,
    /// `--collection-root DIR`: the root of the one collection the command
    /// line can name.
    pub collection_root: Option<String>,
    /// `--collection NAME`: that collection's name (default: its folder's).
    pub collection: Option<String>,
    /// `--tenant NAME`: that collection's tenant (default: the operator);
    /// a tenant to add.
    pub tenant: Option<String>,
    /// `--backup-dir DIR`: the daily catalog copies' folder (default
    /// `/var/backups/tapectl`).
    pub backup_dir: Option<String>,
    /// `--no-timers`: enable no timer.
    pub no_timers: bool,
}

// ── The file ─────────────────────────────────────────────────────────────

/// A value a person may write as a number or as text (`tape-nice = -10`,
/// `tape-nice = ""`; `post-warning-bytes = "99008M"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NumberOrText {
    /// Written as a TOML integer.
    Number(i64),
    /// Written as a TOML string.
    Text(String),
}

impl NumberOrText {
    /// The value as the flag would have carried it.
    pub fn text(&self) -> String {
        match self {
            NumberOrText::Number(n) => n.to_string(),
            NumberOrText::Text(t) => t.clone(),
        }
    }
}

/// `[[location]]`: a place cartridges are kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct LocationAnswer {
    /// The location's name.
    pub name: String,
    /// What `location add --description` records.
    pub description: Option<String>,
}

/// `[[tenant]]`: a tenant to add, beside the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct TenantAnswer {
    /// The tenant's name.
    pub name: String,
    /// What `tenant add --description` records.
    pub description: Option<String>,
}

/// `[[collection]]`: a collection to configure and sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct CollectionAnswer {
    /// The collection's name.
    pub name: String,
    /// The folder whose subfolders are the units.
    pub root: String,
    /// The tenant its units belong to; the operator when left out.
    pub tenant: Option<String>,
    /// How deep under the root a unit folder is; 1 when left out.
    pub unit_depth: Option<u32>,
}

/// The answers file: a TOML file that answers the questions a host always
/// answers the same way (plan 5.4). It replaces the sourced shell profile.
///
/// Every key is a flag's long name, spelled as the flag is (`backup-dir`).
/// A switch is a boolean (`operator-sudo = false`, `no-timers = true`); a
/// flag that may be given twice is a list under the same name
/// (`contender-process = [...]`); and three are lists of tables, which say
/// more than their flags can: `[[location]]`, `[[tenant]]`,
/// `[[collection]]`. A key that is not one of these is refused by name, and
/// so are the keys that are consent and the flags that are about one run
/// ([`Answers::from_text`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Answers {
    /// As `--operator-login`.
    pub operator_login: Option<String>,
    /// As `--state`.
    pub state: Option<String>,
    /// As `--logs`.
    pub logs: Option<String>,
    /// `true` as `--operator-sudo`, `false` as `--no-operator-sudo`.
    pub operator_sudo: Option<bool>,
    /// As `--adopt-keys-from`.
    pub adopt_keys_from: Option<String>,
    /// As `--tape-nice`: an integer, or `""` to never raise.
    pub tape_nice: Option<NumberOrText>,
    /// As `--tape-ionice`.
    pub tape_ionice: Option<String>,
    /// As `--post-warning-bytes`: a size (`"99008M"`) or a number of bytes.
    pub post_warning_bytes: Option<NumberOrText>,
    /// As `--staging-jobs`.
    pub staging_jobs: Option<i64>,
    /// As `--verify-interval-days`.
    pub verify_interval_days: Option<i64>,
    /// As `--contender-process`, given once for each name: the whole list.
    pub contender_process: Option<Vec<String>>,
    /// As `--tar`.
    pub tar: Option<String>,
    /// As `--kit-out`.
    pub kit_out: Option<String>,
    /// As `--rehearse-work`.
    pub rehearse_work: Option<String>,
    /// As `--backup-keep`.
    pub backup_keep: Option<i64>,
    /// As `--staging`.
    pub staging: Option<String>,
    /// As `--device`.
    pub device: Option<String>,
    /// As `--generation`.
    pub generation: Option<String>,
    /// As `--operator`.
    pub operator: Option<String>,
    /// As `--escrow-public-key`, and always the path of the file that holds
    /// the key, never the key (ADR-0012 item 50 keeps it out of git).
    pub escrow_public_key: Option<String>,
    /// As `--backup-dir`.
    pub backup_dir: Option<String>,
    /// `true` as `--no-timers`.
    pub no_timers: Option<bool>,
    /// The mount points this host's folders need: setup makes no folder
    /// while one of them is not mounted, so an unmounted volume never gets a
    /// second archive on the disk under it (the guarantees ledger's G1). The
    /// one key that is no flag's name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires_mount: Vec<String>,
    /// As `--location`, each with its description.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub location: Vec<LocationAnswer>,
    /// The tenants to add, each with its description.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tenant: Vec<TenantAnswer>,
    /// The collections to configure. None unless the file names one
    /// (ADR-0012 item 204).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collection: Vec<CollectionAnswer>,
}

/// Why the answers could not be taken.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AnswersError {
    /// The file could not be read.
    #[error("cannot read the answers file {}: {why}", file.display())]
    Unreadable { file: PathBuf, why: String },

    /// The file is not TOML.
    #[error("the answers file {} is not valid TOML: {why}", file.display())]
    Syntax { file: PathBuf, why: String },

    /// A key that is no flag's name. `key` is `collection.depth` for a key
    /// inside a `[[collection]]` table.
    #[error(
        "the answers file {} has an unknown key `{key}`: every key is the name of a flag of \
         `tapectl setup --system` (`tapectl setup --help` lists them) or `requires-mount`, so \
         it would answer nothing. Correct it or take it out",
        file.display()
    )]
    UnknownKey { file: PathBuf, key: String },

    /// A flag that is about one run, or that a list of tables replaces
    /// (`system`, `answers`, `through`, `collection-root`).
    #[error(
        "the answers file {} holds `{key}`, which is not a key of an answers file: {instead}",
        file.display()
    )]
    NotAFileKey {
        file: PathBuf,
        key: String,
        /// What to do in its place.
        instead: String,
    },

    /// `mint-escrow`, `no-escrow` or `rehearse-serial` in a file.
    #[error(
        "the answers file {} holds `{key}`, which a file may not carry: {why}",
        file.display()
    )]
    ConsentInFile {
        file: PathBuf,
        key: String,
        /// Why this key is the command line's alone.
        why: String,
    },

    /// A key whose value is of the wrong kind (`staging-jobs = "two"`).
    #[error("the answers file {}: {why}", file.display())]
    Invalid { file: PathBuf, why: String },

    /// `escrow-public-key` in a file is the key itself.
    #[error(
        "the answers file {} gives `escrow-public-key` as a key: write the path of the file \
         that holds it (escrow-public-key = \"/etc/tapectl/escrow.pub\"), which keeps the key \
         out of a file that may be in git",
        file.display()
    )]
    EscrowKeyNotAPath { file: PathBuf },

    /// The escrow public key, or the file that holds it, is no key tapectl
    /// can encrypt to: malformed, X25519, or the file is not there.
    #[error("{origin} is not a post-quantum escrow public key: {why}. Nothing was made")]
    EscrowKeyInvalid {
        /// The flag or the file's key that gave it.
        origin: String,
        /// The key reader's own words; they never hold a secret.
        why: String,
    },

    /// The file text holds a secret key. Neither it nor the line is shown.
    #[error(
        "the answers file {} holds an age secret key, which belongs in no answers file (it may \
         be in git, and setup prints and logs its answers); it is not shown. Take it out, and \
         treat that key as seen",
        file.display()
    )]
    SecretInFile { file: PathBuf },

    /// A value one of [`super::values`]' types refused.
    #[error(transparent)]
    Value(#[from] ValueError),

    /// Two tables of one list with the same name.
    #[error("{origin} names the {what} \"{name}\" twice")]
    DuplicateName {
        /// `location`, `tenant` or `collection`.
        what: String,
        name: String,
        /// The flag or the file that named it twice.
        origin: String,
    },

    /// `--collection NAME` with no `--collection-root`.
    #[error(
        "--collection {name} names a collection and nothing says where it is: pass \
         --collection-root DIR, or write a [[collection]] table in the answers file. Setup \
         never asks for a collection's root (a fresh install configures none unless one is \
         named)"
    )]
    CollectionWithoutRoot { name: String },

    /// Two of: an escrow public key to adopt, `--mint-escrow`, `--no-escrow`.
    #[error(
        "{one} and {other} disagree about the escrow key: an archive adopts one, mints one, or \
         has none, for its whole life. Drop one of the two"
    )]
    EscrowAnswersDisagree {
        /// The first of the two answers, as its flag or the file's key.
        one: String,
        /// The second.
        other: String,
    },

    /// This host recorded an answers file, and this run named none.
    #[error(
        "this host was set up with the answers file {recorded} (recorded in \
         /etc/default/tapectl), and this run names none: a run with other answers could move \
         its folders. Run `tapectl setup --system --answers {recorded}`, or `--answers \
         {ANSWERS_NONE}` to run with the built-in defaults and the flags alone"
    )]
    RecordedAnswersNotGiven {
        /// The file the host recorded.
        recorded: String,
    },
}

impl Answers {
    /// Read the answers in `text`, which is `file`'s (named in every
    /// refusal). In this order: text that holds a secret key anywhere, a
    /// comment included, is [`AnswersError::SecretInFile`], before a refusal
    /// that quotes the text could repeat it; text that is not TOML is
    /// [`AnswersError::Syntax`]; a consent key is
    /// [`AnswersError::ConsentInFile`]; a flag that is about one run is
    /// [`AnswersError::NotAFileKey`]; any other key that is no flag's name,
    /// at the top or in a list's table, is [`AnswersError::UnknownKey`]; a
    /// value of the wrong kind is [`AnswersError::Invalid`]. The values
    /// themselves are checked later, by [`Resolved::resolve`].
    pub fn from_text(text: &str, file: &Path) -> Result<Answers, AnswersError> {
        if refuse_secret("", text).is_err() {
            return Err(AnswersError::SecretInFile {
                file: file.to_path_buf(),
            });
        }
        let table: toml::Table =
            text.parse()
                .map_err(|e: toml::de::Error| AnswersError::Syntax {
                    file: file.to_path_buf(),
                    why: e.to_string(),
                })?;
        refuse_keys(&table, file)?;
        toml::from_str(text).map_err(|e| AnswersError::Invalid {
            file: file.to_path_buf(),
            why: e.to_string(),
        })
    }

    /// Read the answers file at `file`, as the calling account
    /// ([`AnswersError::Unreadable`] when it cannot), then as
    /// [`Answers::from_text`].
    pub fn load(file: &Path) -> Result<Answers, AnswersError> {
        let text = std::fs::read_to_string(file).map_err(|e| AnswersError::Unreadable {
            file: file.to_path_buf(),
            why: e.to_string(),
        })?;
        Answers::from_text(&text, file)
    }
}

/// Refuse a consent key, then any key that is not a flag's name.
fn refuse_keys(table: &toml::Table, file: &Path) -> Result<(), AnswersError> {
    let file = || file.to_path_buf();
    for (key, value) in table {
        // A consent key is refused as consent however it is spelled.
        let kebab = key.replace('_', "-");
        if let Some((consent, why)) = CONSENT_KEYS.iter().find(|(k, _)| *k == kebab) {
            return Err(AnswersError::ConsentInFile {
                file: file(),
                key: consent.to_string(),
                why: why.to_string(),
            });
        }
        if let Some((not_a_key, instead)) = NOT_FILE_KEYS.iter().find(|(k, _)| *k == kebab) {
            return Err(AnswersError::NotAFileKey {
                file: file(),
                key: not_a_key.to_string(),
                instead: instead.to_string(),
            });
        }
        if !KEYS.contains(&key.as_str()) {
            return Err(AnswersError::UnknownKey {
                file: file(),
                key: key.clone(),
            });
        }
        let Some((_, allowed)) = LIST_KEYS.iter().find(|(list, _)| list == key) else {
            continue;
        };
        let tables = value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_table());
        for item in tables {
            if let Some(unknown) = item.keys().find(|k| !allowed.contains(&k.as_str())) {
                return Err(AnswersError::UnknownKey {
                    file: file(),
                    key: format!("{key}.{unknown}"),
                });
            }
        }
    }
    Ok(())
}

// ── The recorded answers file ────────────────────────────────────────────

/// What `--answers` said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswersArg {
    /// No `--answers`.
    NotGiven,
    /// `--answers none`.
    None,
    /// `--answers FILE`, as an absolute path fit to be recorded.
    File(CheckedPath),
}

impl AnswersArg {
    /// Read `--answers`' value. `none` is [`AnswersArg::None`]. Anything
    /// else is a file: a relative path is taken from `cwd` (the folder
    /// setup was run in) and its `.` and `..` are resolved by their text, so
    /// the path that is recorded means the same file from anywhere. A path
    /// `/etc/default/tapectl` could not carry is a [`ValueError`].
    pub fn from_flag(flag: Option<&str>, cwd: &Path) -> Result<AnswersArg, AnswersError> {
        let Some(value) = flag else {
            return Ok(AnswersArg::NotGiven);
        };
        if value == ANSWERS_NONE {
            return Ok(AnswersArg::None);
        }
        if value.is_empty() {
            return Err(ValueError::Empty {
                flag: "--answers".to_string(),
            }
            .into());
        }
        let mut absolute = PathBuf::new();
        for part in cwd.join(value).components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    absolute.pop();
                }
                other => absolute.push(other),
            }
        }
        Ok(AnswersArg::File(CheckedPath::new(
            "--answers",
            &absolute.to_string_lossy(),
        )?))
    }
}

/// Which answers file a run goes on with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswersChoice {
    /// None: the built-in defaults and the flags. What the host recorded, if
    /// anything, stays recorded.
    NoFile,
    /// This file, which becomes what the host records.
    File {
        /// The file to read, and to record.
        file: CheckedPath,
        /// The other file this host was set up with, when it recorded one
        /// and this is not it: the run says so before it goes on.
        replaces: Option<String>,
    },
}

/// One value of `/etc/default/tapectl`, read from that file's text: what
/// follows `KEY=` on the last line that sets `key`, or `None` when no line
/// does. A value that is there and empty is `Some("")`: `TAPECTL_TAPE_NICE=`
/// says the raise is off, which is not the same as saying nothing. The file is the units' `EnvironmentFile=`:
/// one `KEY=value` a line, nothing quoted (every value written there passed
/// [`super::values`]), `#` lines comments.
pub fn defaults_value(defaults_file: &str, key: &str) -> Option<String> {
    defaults_file
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix(key)?.strip_prefix('='))
        .next_back()
        .map(|value| value.trim().to_string())
}

/// The answers file's path that `/etc/default/tapectl` records
/// (`TAPECTL_SETUP_ANSWERS=`), read from that file's text.
pub fn recorded_answers(defaults_file: &str) -> Option<String> {
    defaults_value(defaults_file, RECORDED_ANSWERS_KEY).filter(|value| !value.is_empty())
}

/// The recorded-answers rule (plan 5.4; ADR-0012 item 187): given the path
/// this host recorded (`recorded`, from [`recorded_answers`]) and what
/// `--answers` said, go on, or refuse.
///
/// - `--answers FILE`: go on with FILE, whatever was recorded; when another
///   file was recorded, the choice names it (`replaces`).
/// - `--answers none`: go on with no file; the record stays.
/// - no `--answers`, nothing recorded: go on with no file.
/// - no `--answers`, a file recorded: refused
///   ([`AnswersError::RecordedAnswersNotGiven`]), naming the file and
///   `--answers none`.
pub fn recorded_answers_rule(
    recorded: Option<&str>,
    arg: &AnswersArg,
) -> Result<AnswersChoice, AnswersError> {
    match (arg, recorded) {
        (AnswersArg::File(file), recorded) => Ok(AnswersChoice::File {
            file: file.clone(),
            replaces: recorded
                .filter(|recorded| *recorded != file.as_str())
                .map(str::to_string),
        }),
        (AnswersArg::None, _) | (AnswersArg::NotGiven, None) => Ok(AnswersChoice::NoFile),
        (AnswersArg::NotGiven, Some(recorded)) => Err(AnswersError::RecordedAnswersNotGiven {
            recorded: recorded.to_string(),
        }),
    }
}

// ── What the two come to ─────────────────────────────────────────────────

/// Where a resolved value came from. The order is the order of precedence:
/// the smallest wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// A flag on the command line.
    Flag,
    /// The answers file.
    File,
    /// What the host already has: `config.toml`, the catalog or
    /// `/etc/default/tapectl` ([`OnHost`]).
    Host,
    /// None of them: the built-in default.
    Default,
}

/// One resolved value, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer<T> {
    /// The value, checked.
    pub value: T,
    /// What gave it.
    pub source: Source,
}

impl<T> Answer<T> {
    /// Whether someone chose this value for this run (a flag or the file),
    /// as against its being the host's own or the default. A step names the
    /// difference between a chosen value and the one in [`Resolved::on_host`]
    /// and asks before it changes it (#502; under `--yes` it is refused
    /// unless the source is [`Source::Flag`]).
    pub fn chosen(&self) -> bool {
        matches!(self.source, Source::Flag | Source::File)
    }
}

/// The priority of tape commands: two values checked as a pair (the ionice
/// arguments mean nothing while the raise is off), each with its own source.
/// A step compares each with [`Resolved::on_host`] by that source alone: one
/// given on the command line consents to nothing about the other (#502).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorityAnswer {
    /// The pair, checked.
    pub value: TapePriority,
    /// What gave the nice value.
    pub nice_source: Source,
    /// What gave the ionice arguments.
    pub ionice_source: Source,
}

/// What the host already has for the values a later run must not move by
/// saying nothing (the guarantees ledger's G3; #502): from the archive's
/// state and `/etc/default/tapectl` ([`OnHost::read`]). `None`: the host has
/// none yet. The texts are as they were found; [`Resolved::resolve`] checks
/// the ones it takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnHost {
    /// `[paths] state` of the system config.
    pub state: Option<String>,
    /// `[paths] logs`.
    pub logs: Option<String>,
    /// `[staging] directory`, of a config that has a `[paths]` table.
    pub staging: Option<String>,
    /// The operator tenant's name, from the catalog.
    pub operator: Option<String>,
    /// `TAPECTL_BACKUP_DIR`.
    pub backup_dir: Option<String>,
    /// `TAPECTL_BACKUP_KEEP`.
    pub backup_keep: Option<String>,
    /// `TAPECTL_TAPE_NICE`; `Some("")` is the raise turned off.
    pub tape_nice: Option<String>,
    /// `TAPECTL_TAPE_IONICE`.
    pub tape_ionice: Option<String>,
    /// `TAPECTL_OPERATOR_SUDO`: `yes` or `no`; anything else is no answer.
    pub operator_sudo: Option<bool>,
    /// `TAPECTL_REHEARSE_WORK`.
    pub rehearse_work: Option<String>,
}

impl OnHost {
    /// Read what the host has from `archive` (what the service user's side
    /// reported) and `defaults_file` (the text of `/etc/default/tapectl`,
    /// `None` when there is none).
    pub fn read(archive: &ArchiveState, defaults_file: Option<&str>) -> OnHost {
        let value = |key: &str| defaults_file.and_then(|text| defaults_value(text, key));
        let set = |key: &str| value(key).filter(|v| !v.is_empty());
        let text = |path: &PathBuf| path.to_string_lossy().into_owned();
        let paths = archive.paths.as_ref();
        OnHost {
            state: paths.and_then(|p| p.state.as_ref()).map(text),
            logs: paths.and_then(|p| p.logs.as_ref()).map(text),
            staging: paths
                .and(archive.config.facts())
                .map(|config| config.staging_dir.clone()),
            operator: archive.archive.as_ref().and_then(|a| a.operator.clone()),
            backup_dir: set("TAPECTL_BACKUP_DIR"),
            backup_keep: set("TAPECTL_BACKUP_KEEP"),
            tape_nice: value("TAPECTL_TAPE_NICE"),
            tape_ionice: value("TAPECTL_TAPE_IONICE"),
            operator_sudo: match value("TAPECTL_OPERATOR_SUDO").as_deref() {
                Some("yes") => Some(true),
                Some("no") => Some(false),
                _ => None,
            },
            rehearse_work: set("TAPECTL_REHEARSE_WORK"),
        }
    }
}

/// A place cartridges are kept, to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationSpec {
    pub name: LocationName,
    pub description: Option<Description>,
}

/// A tenant to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantSpec {
    pub name: TenantName,
    pub description: Option<Description>,
}

/// A collection to configure and sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionSpec {
    pub name: CollectionName,
    /// The folder whose subfolders are the units.
    pub root: ArgumentPath,
    /// The tenant its units belong to; `None` is the operator.
    pub tenant: Option<TenantName>,
    /// How deep under the root a unit folder is.
    pub unit_depth: u32,
}

/// The answers a run goes on with: flags over file over what the host has
/// over defaults, every value checked ([`Resolved::resolve`]).
///
/// A field that is an [`Answer`] always has a value (it has a default). A
/// field that is an `Option<Answer<_>>` has none when no one gave one: the
/// step leaves what is on the host as it is, or asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The answers file this run read, to record in `/etc/default/tapectl`.
    /// `None`: no file this run, and what the host recorded stays.
    pub answers_file: Option<CheckedPath>,
    /// What the host had when this run began, for the step that names a
    /// value it would change.
    pub on_host: OnHost,
    /// The mount points that must be mounted before a folder is made.
    pub requires_mounts: Vec<CheckedPath>,
    /// The login to put in `tapectl-ops`; default: the account running setup.
    pub operator_login: Answer<Login>,
    /// The operator tenant's name; default: the operator's login.
    pub operator: Answer<TenantName>,
    /// The state folder; default `/var/lib/tapectl`.
    pub state: Answer<CheckedPath>,
    /// The session logs' folder; default `/var/log/tapectl`.
    pub logs: Answer<CheckedPath>,
    /// The staging folder; default `<state>/staging`.
    pub staging: Answer<CheckedPath>,
    /// The daily catalog copies' folder; default `/var/backups/tapectl`.
    /// Never the state folder nor inside it.
    pub backup_dir: Answer<CheckedPath>,
    /// How many daily copies the backup keeps; default 14.
    pub backup_keep: Answer<BackupKeep>,
    /// The Heir Kit's folder; default `/var/cache/tapectl/heir-kit`.
    pub kit_out: Answer<CheckedPath>,
    /// The rehearsal's work folder; default `/var/cache/tapectl/rehearsal`.
    pub rehearse_work: Answer<CheckedPath>,
    /// Whether operators may run tapectl as the service user without a
    /// password. `None`: not answered, so it is asked.
    pub operator_sudo: Option<Answer<bool>>,
    /// The folder of keys to adopt. `None`: mint.
    pub adopt_keys_from: Option<Answer<ArgumentPath>>,
    /// The priority of tape commands; default nice -10, ionice `-c2 -n0`.
    pub tape_priority: PriorityAnswer,
    /// The drive's by-id node. `None`: found, or asked.
    pub device: Option<Answer<CheckedPath>>,
    /// The generation the drive writes. `None`: read from its model.
    pub generation: Option<Answer<Generation>>,
    /// The drive's `post_warning_bytes`. `None`: not set by this run.
    pub post_warning_bytes: Option<Answer<Size>>,
    /// `[staging] jobs`. `None`: config's is left.
    pub staging_jobs: Option<Answer<StagingJobs>>,
    /// `[defaults] verify_interval_days`. `None`: config's is left.
    pub verify_interval_days: Option<Answer<VerifyIntervalDays>>,
    /// The whole of `[host_check] contender_processes`. `None`: config's is
    /// left; an empty list is a list.
    pub contender_processes: Option<Answer<Vec<Word>>>,
    /// `[tar] binary`. `None`: config's is left.
    pub tar: Option<Answer<CheckedPath>>,
    /// The escrow public key to adopt. `None`: minted, or none at all, when
    /// the command line says so, else asked.
    pub escrow_public_key: Option<Answer<EscrowKey>>,
    /// `--mint-escrow`: the command line's consent to mint a new escrow
    /// identity. Never from a file, never beside a key to adopt.
    pub mint_escrow: bool,
    /// `--no-escrow`: the command line's consent to an archive with no
    /// escrow key. Never from a file, never beside the other two.
    pub no_escrow: bool,
    /// `--through STEP`: the step to stop after, as given. The driver
    /// refuses a name that is no step's before the first step runs.
    pub through: Option<Word>,
    /// `--rehearse-serial`: the command line's consent to erase this test
    /// cartridge in the rehearsal. Never from a file.
    pub rehearse_serial: Option<Word>,
    /// Enable no timer.
    pub no_timers: bool,
    /// The places cartridges are kept; default `home` and `offsite`.
    pub locations: Answer<Vec<LocationSpec>>,
    /// The tenants to add beside the operator: the file's, then `--tenant`'s
    /// when the file does not name it.
    pub tenants: Vec<TenantSpec>,
    /// The collections to configure; default none (ADR-0012 item 204).
    pub collections: Answer<Vec<CollectionSpec>>,
}

/// How a refusal names where a value came from: the flag, the file's key,
/// or the flag whose default it is.
fn origin(key: &str, source: Source, file: Option<&Path>) -> String {
    match (source, file) {
        (Source::Flag, _) => format!("--{key}"),
        (Source::File, Some(file)) => format!("`{key}` in {}", file.display()),
        (Source::File, None) => format!("`{key}`"),
        (Source::Host, _) => format!("{key} as this host has it (pass --{key})"),
        (Source::Default, _) => format!("--{key} (its default)"),
    }
}

/// Flags over file over default, for a value the host keeps nowhere this
/// run reads it from.
fn pick<T>(flag: Option<T>, file: Option<T>, default: Option<T>) -> Option<(T, Source)> {
    pick_over_host(flag, file, None, default)
}

/// Flags over file over what the host has over default.
fn pick_over_host<T>(
    flag: Option<T>,
    file: Option<T>,
    host: Option<T>,
    default: Option<T>,
) -> Option<(T, Source)> {
    flag.map(|v| (v, Source::Flag))
        .or(file.map(|v| (v, Source::File)))
        .or(host.map(|v| (v, Source::Host)))
        .or(default.map(|v| (v, Source::Default)))
}

/// One key's whole resolution: pick, then check.
struct Key<'a> {
    name: &'a str,
    file: Option<&'a Path>,
}

impl Key<'_> {
    /// The picked value through `check`, which is handed what to call the
    /// value in a refusal.
    fn checked<V, T>(
        &self,
        picked: Option<(V, Source)>,
        check: impl FnOnce(&str, V) -> Result<T, ValueError>,
    ) -> Result<Option<Answer<T>>, ValueError> {
        let Some((value, source)) = picked else {
            return Ok(None);
        };
        Ok(Some(Answer {
            value: check(&origin(self.name, source, self.file), value)?,
            source,
        }))
    }
}

/// A value that has a default always resolves.
fn always<T>(answer: Option<Answer<T>>) -> Answer<T> {
    answer.expect("a key with a default always has a value")
}

/// Refuse a name given twice in one list.
fn refuse_twice<'a>(
    what: &str,
    names: impl Iterator<Item = &'a str>,
    origin: &str,
) -> Result<(), AnswersError> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(AnswersError::DuplicateName {
                what: what.to_string(),
                name: name.to_string(),
                origin: origin.to_string(),
            });
        }
    }
    Ok(())
}

impl Resolved {
    /// Resolve the flags over the file over what the host has over the
    /// defaults, and check every value, before any step runs.
    ///
    /// `file` is the answers file this run reads and what it held, when
    /// there is one ([`recorded_answers_rule`] says which). `on_host` is what
    /// the host already has ([`OnHost::read`]). `places` gives
    /// the default folders. `user` is the login of the account running
    /// setup (`$USER`, as [`crate::setup::Facts::user`] has it), the default
    /// of `--operator-login`.
    ///
    /// The refusals, each before anything is made: a value its type in
    /// [`super::values`] refuses ([`AnswersError::Value`], naming the flag or
    /// the file's key); a backup folder in the state folder; an escrow key
    /// written into the file ([`AnswersError::EscrowKeyNotAPath`]); two
    /// answers to the escrow question ([`AnswersError::EscrowAnswersDisagree`]);
    /// `--collection` without `--collection-root`
    /// ([`AnswersError::CollectionWithoutRoot`]); a location, tenant or
    /// collection named twice ([`AnswersError::DuplicateName`]).
    pub fn resolve(
        flags: &SystemFlags,
        file: Option<(&CheckedPath, &Answers)>,
        on_host: &OnHost,
        places: &SystemPlaces,
        user: &str,
    ) -> Result<Resolved, AnswersError> {
        let none = Answers::default();
        let answers = file.map_or(&none, |(_, answers)| answers);
        let file_path = file.map(|(path, _)| path.as_path());
        let key = |name| Key {
            name,
            file: file_path,
        };
        let place = |dir: PathBuf| Some(dir.to_string_lossy().into_owned());
        let path = |flag: &str, value: String| CheckedPath::new(flag, &value);

        let operator_login = always(key("operator-login").checked(
            pick(
                flags.operator_login.clone(),
                answers.operator_login.clone(),
                Some(user.to_string()),
            ),
            |flag, v| Login::new(flag, &v),
        )?);
        let operator = always(key("operator").checked(
            pick_over_host(
                flags.operator.clone(),
                answers.operator.clone(),
                on_host.operator.clone(),
                Some(operator_login.value.as_str().to_string()),
            ),
            |flag, v| TenantName::new(flag, &v),
        )?);

        let state = always(key("state").checked(
            pick_over_host(
                flags.state.clone(),
                answers.state.clone(),
                on_host.state.clone(),
                place(places.default_state_dir()),
            ),
            path,
        )?);
        let logs = always(key("logs").checked(
            pick_over_host(
                flags.logs.clone(),
                answers.logs.clone(),
                on_host.logs.clone(),
                place(places.default_logs_dir()),
            ),
            path,
        )?);
        let staging_default = state
            .value
            .child(&origin("staging", Source::Default, file_path), "staging")?;
        let staging = always(key("staging").checked(
            pick_over_host(
                flags.staging.clone(),
                answers.staging.clone(),
                on_host.staging.clone(),
                Some(staging_default.to_string()),
            ),
            path,
        )?);
        let backup_dir = always(key("backup-dir").checked(
            pick_over_host(
                flags.backup_dir.clone(),
                answers.backup_dir.clone(),
                on_host.backup_dir.clone(),
                place(places.default_backup_dir()),
            ),
            path,
        )?);
        backup_outside_state(
            &origin("backup-dir", backup_dir.source, file_path),
            &backup_dir.value,
            &state.value,
        )?;
        let kit_out = always(key("kit-out").checked(
            pick(
                flags.kit_out.clone(),
                answers.kit_out.clone(),
                place(places.heir_kit_dir()),
            ),
            path,
        )?);
        let rehearse_work = always(key("rehearse-work").checked(
            pick_over_host(
                flags.rehearse_work.clone(),
                answers.rehearse_work.clone(),
                on_host.rehearse_work.clone(),
                place(places.rehearsal_work_dir()),
            ),
            path,
        )?);

        let operator_sudo = pick_over_host(
            flags.operator_sudo,
            answers.operator_sudo,
            on_host.operator_sudo,
            None,
        )
        .map(|(value, source)| Answer { value, source });
        let adopt_keys_from = key("adopt-keys-from").checked(
            pick(
                flags.adopt_keys_from.clone(),
                answers.adopt_keys_from.clone(),
                None,
            ),
            |flag, v| ArgumentPath::new(flag, &v),
        )?;

        let (nice, nice_source) = pick_over_host(
            flags.tape_nice.clone(),
            answers.tape_nice.as_ref().map(NumberOrText::text),
            on_host.tape_nice.clone(),
            Some(DEFAULT_TAPE_NICE.to_string()),
        )
        .expect("it has a default");
        // A host whose raise is off keeps no ionice arguments, which is no
        // answer to what they are once it is turned on.
        let ionice_on_host = on_host
            .tape_ionice
            .clone()
            .filter(|v| !v.is_empty() || on_host.tape_nice.as_deref() != Some(""));
        let (ionice, ionice_source) = pick_over_host(
            flags.tape_ionice.clone(),
            answers.tape_ionice.clone(),
            ionice_on_host,
            Some(DEFAULT_TAPE_IONICE.to_string()),
        )
        .expect("it has a default");
        let tape_priority = PriorityAnswer {
            value: TapePriority::new(
                &origin("tape-nice", nice_source, file_path),
                &nice,
                &origin("tape-ionice", ionice_source, file_path),
                &ionice,
            )?,
            nice_source,
            ionice_source,
        };

        let device = key("device").checked(
            pick(flags.device.clone(), answers.device.clone(), None),
            path,
        )?;
        let generation = key("generation").checked(
            pick(flags.generation.clone(), answers.generation.clone(), None),
            |flag, v| Generation::new(flag, &v),
        )?;
        let post_warning_bytes = key("post-warning-bytes").checked(
            pick(
                flags.post_warning_bytes.clone(),
                answers.post_warning_bytes.as_ref().map(NumberOrText::text),
                None,
            ),
            |flag, v| Size::new(flag, &v),
        )?;
        let staging_jobs = key("staging-jobs").checked(
            pick(flags.staging_jobs, answers.staging_jobs, None),
            StagingJobs::new,
        )?;
        let verify_interval_days = key("verify-interval-days").checked(
            pick(
                flags.verify_interval_days,
                answers.verify_interval_days,
                None,
            ),
            VerifyIntervalDays::new,
        )?;
        let keep_on_host = on_host
            .backup_keep
            .as_deref()
            .map(|text| {
                text.parse::<i64>().map_err(|_| ValueError::BackupKeep {
                    flag: origin("backup-keep", Source::Host, file_path),
                    value: text.to_string(),
                })
            })
            .transpose()?;
        let backup_keep = always(key("backup-keep").checked(
            pick_over_host(
                flags.backup_keep,
                answers.backup_keep,
                keep_on_host,
                Some(DEFAULT_BACKUP_KEEP),
            ),
            BackupKeep::new,
        )?);
        let contender_flag = Some(flags.contender_process.clone()).filter(|v| !v.is_empty());
        let contender_processes =
            match pick(contender_flag, answers.contender_process.clone(), None) {
                None => None,
                Some((names, source)) => {
                    let flag = origin("contender-process", source, file_path);
                    let value = names
                        .iter()
                        .map(|name| Word::new(&flag, name))
                        .collect::<Result<Vec<_>, _>>()?;
                    Some(Answer { value, source })
                }
            };
        let tar = key("tar").checked(pick(flags.tar.clone(), answers.tar.clone(), None), path)?;

        let escrow_public_key = key("escrow-public-key").checked(
            pick(
                flags.escrow_public_key.clone(),
                answers.escrow_public_key.clone(),
                None,
            ),
            |flag, v| EscrowKey::new(flag, &v),
        )?;
        if let (Some(key), Some(file)) = (&escrow_public_key, file_path) {
            if key.source == Source::File && matches!(key.value, EscrowKey::Literal(_)) {
                return Err(AnswersError::EscrowKeyNotAPath {
                    file: file.to_path_buf(),
                });
            }
        }
        let mut escrow_answers = Vec::new();
        if let Some(key) = &escrow_public_key {
            escrow_answers.push(origin("escrow-public-key", key.source, file_path));
        }
        if flags.mint_escrow {
            escrow_answers.push("--mint-escrow".to_string());
        }
        if flags.no_escrow {
            escrow_answers.push("--no-escrow".to_string());
        }
        if let [one, other, ..] = &escrow_answers[..] {
            return Err(AnswersError::EscrowAnswersDisagree {
                one: one.clone(),
                other: other.clone(),
            });
        }
        let through = flags
            .through
            .as_deref()
            .map(|step| Word::new("--through", step))
            .transpose()?;
        let rehearse_serial = flags
            .rehearse_serial
            .as_deref()
            .map(|serial| Word::new("--rehearse-serial", serial))
            .transpose()?;

        let description = |flag: &str, text: &Option<String>| {
            text.as_deref()
                .map(|t| Description::new(flag, t))
                .transpose()
        };

        let locations = if !flags.location.is_empty() {
            let value = flags
                .location
                .iter()
                .map(|name| {
                    Ok(LocationSpec {
                        name: LocationName::new("--location", name)?,
                        description: None,
                    })
                })
                .collect::<Result<Vec<_>, ValueError>>()?;
            Answer {
                value,
                source: Source::Flag,
            }
        } else if !answers.location.is_empty() {
            let value = answers
                .location
                .iter()
                .map(|l| {
                    Ok(LocationSpec {
                        name: LocationName::new(
                            &origin("location.name", Source::File, file_path),
                            &l.name,
                        )?,
                        description: description(
                            &origin("location.description", Source::File, file_path),
                            &l.description,
                        )?,
                    })
                })
                .collect::<Result<Vec<_>, ValueError>>()?;
            Answer {
                value,
                source: Source::File,
            }
        } else {
            let value = DEFAULT_LOCATIONS
                .iter()
                .map(|name| {
                    Ok(LocationSpec {
                        name: LocationName::new("--location (its default)", name)?,
                        description: None,
                    })
                })
                .collect::<Result<Vec<_>, ValueError>>()?;
            Answer {
                value,
                source: Source::Default,
            }
        };
        refuse_twice(
            "location",
            locations.value.iter().map(|l| l.name.as_str()),
            &origin("location", locations.source, file_path),
        )?;

        let mut tenants = answers
            .tenant
            .iter()
            .map(|t| {
                Ok(TenantSpec {
                    name: TenantName::new(
                        &origin("tenant.name", Source::File, file_path),
                        &t.name,
                    )?,
                    description: description(
                        &origin("tenant.description", Source::File, file_path),
                        &t.description,
                    )?,
                })
            })
            .collect::<Result<Vec<_>, ValueError>>()?;
        refuse_twice(
            "tenant",
            tenants.iter().map(|t| t.name.as_str()),
            &origin("tenant", Source::File, file_path),
        )?;
        let flag_tenant = flags
            .tenant
            .as_deref()
            .map(|name| TenantName::new("--tenant", name))
            .transpose()?;
        if let Some(name) = &flag_tenant {
            if !tenants.iter().any(|t| &t.name == name) {
                tenants.push(TenantSpec {
                    name: name.clone(),
                    description: None,
                });
            }
        }

        let collections = if let Some(root) = &flags.collection_root {
            let root = ArgumentPath::new("--collection-root", root)?;
            let name = match &flags.collection {
                Some(name) => CollectionName::new("--collection", name)?,
                None => CollectionName::new(
                    "--collection (its default, the root folder's name)",
                    &root
                        .as_path()
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )?,
            };
            Answer {
                value: vec![CollectionSpec {
                    name,
                    root,
                    tenant: flag_tenant,
                    unit_depth: 1,
                }],
                source: Source::Flag,
            }
        } else if let Some(name) = &flags.collection {
            refuse_secret("--collection", name)?;
            return Err(AnswersError::CollectionWithoutRoot { name: name.clone() });
        } else {
            let value = answers
                .collection
                .iter()
                .map(|c| {
                    Ok(CollectionSpec {
                        name: CollectionName::new(
                            &origin("collection.name", Source::File, file_path),
                            &c.name,
                        )?,
                        root: ArgumentPath::new(
                            &origin("collection.root", Source::File, file_path),
                            &c.root,
                        )?,
                        tenant: c
                            .tenant
                            .as_deref()
                            .map(|t| {
                                TenantName::new(
                                    &origin("collection.tenant", Source::File, file_path),
                                    t,
                                )
                            })
                            .transpose()?,
                        unit_depth: c.unit_depth.unwrap_or(1),
                    })
                })
                .collect::<Result<Vec<_>, ValueError>>()?;
            let source = if value.is_empty() {
                Source::Default
            } else {
                Source::File
            };
            Answer { value, source }
        };
        refuse_twice(
            "collection",
            collections.value.iter().map(|c| c.name.as_str()),
            &origin("collection", collections.source, file_path),
        )?;

        let requires_mounts = answers
            .requires_mount
            .iter()
            .map(|dir| CheckedPath::new(&origin("requires-mount", Source::File, file_path), dir))
            .collect::<Result<Vec<_>, ValueError>>()?;

        Ok(Resolved {
            answers_file: file.map(|(path, _)| path.clone()),
            on_host: on_host.clone(),
            requires_mounts,
            operator_login,
            operator,
            state,
            logs,
            staging,
            backup_dir,
            backup_keep,
            kit_out,
            rehearse_work,
            operator_sudo,
            adopt_keys_from,
            tape_priority,
            device,
            generation,
            post_warning_bytes,
            staging_jobs,
            verify_interval_days,
            contender_processes,
            tar,
            escrow_public_key,
            mint_escrow: flags.mint_escrow,
            no_escrow: flags.no_escrow,
            through,
            rehearse_serial,
            no_timers: flags.no_timers || answers.no_timers == Some(true),
            locations,
            tenants,
            collections,
        })
    }

    /// Parse the escrow public key this run would adopt, before the first
    /// step (the guarantees ledger's G14; the user mode does the same): a
    /// typed-out key, or the file it names, read as the calling account. An
    /// X25519 or malformed key, a file that holds a secret, and a file that
    /// is not there are [`AnswersError::EscrowKeyInvalid`].
    ///
    /// A file this account may not read is not refused
    /// ([`EscrowKeyCheck::LeftToInit`]): on a fresh host the operator is not
    /// yet in the group that reads `/etc/tapectl`, and `init`, which runs as
    /// the service user, parses the key again before it makes anything.
    pub fn check_escrow_key(&self) -> Result<EscrowKeyCheck, AnswersError> {
        let Some(key) = &self.escrow_public_key else {
            return Ok(EscrowKeyCheck::NoKey);
        };
        if let EscrowKey::File(path) = &key.value {
            if let Err(e) = std::fs::File::open(path.as_path()) {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    return Ok(EscrowKeyCheck::LeftToInit(path.clone()));
                }
            }
        }
        match crate::crypto::keys::read_or_parse_public_key(key.value.as_str()) {
            Ok(_) => Ok(EscrowKeyCheck::Good),
            Err(e) => Err(AnswersError::EscrowKeyInvalid {
                origin: origin(
                    "escrow-public-key",
                    key.source,
                    self.answers_file.as_ref().map(CheckedPath::as_path),
                ),
                why: e.to_string(),
            }),
        }
    }
}

/// What [`Resolved::check_escrow_key`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EscrowKeyCheck {
    /// No key to adopt was given.
    NoKey,
    /// The key parses, as a key tapectl can encrypt to.
    Good,
    /// This account may not read the file: `init` judges it.
    LeftToInit(ArgumentPath),
}

#[cfg(test)]
mod tests {
    use super::super::state::{CatalogFacts, PathsFacts};
    use super::*;

    fn file() -> PathBuf {
        PathBuf::from("/etc/tapectl/host.toml")
    }

    fn parse(text: &str) -> Result<Answers, AnswersError> {
        Answers::from_text(text, &file())
    }

    fn checked(path: &str) -> CheckedPath {
        CheckedPath::new("test", path).unwrap()
    }

    /// `/etc/default/tapectl` as a set-up host has it.
    fn a_set_up_host() -> OnHost {
        let mut archive = ArchiveState {
            paths: Some(PathsFacts {
                state: Some("/srv/meta/tapectl".into()),
                logs: Some("/srv/meta/logs".into()),
            }),
            ..ArchiveState::default()
        };
        archive.archive = Some(CatalogFacts {
            operator: Some("archivist".into()),
            ..CatalogFacts::default()
        });
        OnHost::read(
            &archive,
            Some(
                "TAPECTL_BACKUP_DIR=/srv/backup\nTAPECTL_BACKUP_KEEP=30\nTAPECTL_TAPE_NICE=\n\
                 TAPECTL_TAPE_IONICE=\nTAPECTL_OPERATOR_SUDO=no\n\
                 TAPECTL_REHEARSE_WORK=/srv/rehearsal\n",
            ),
        )
    }

    /// The guarantees ledger's G3 (#502): a later run that names nothing
    /// keeps what the host has; a file wins over it, and a flag over both.
    #[test]
    fn what_the_host_has_wins_over_a_default_and_loses_to_an_answer() {
        let host = a_set_up_host();
        let places = SystemPlaces::host();
        let resolve = |flags: &SystemFlags, text: &str| {
            let path = checked("/etc/tapectl/host.toml");
            let answers = parse(text).unwrap();
            Resolved::resolve(flags, Some((&path, &answers)), &host, &places, "mikmorg")
        };
        let r = resolve(&SystemFlags::default(), "").unwrap();
        for (answer, value) in [
            (&r.state, "/srv/meta/tapectl"),
            (&r.logs, "/srv/meta/logs"),
            (&r.backup_dir, "/srv/backup"),
            (&r.rehearse_work, "/srv/rehearsal"),
        ] {
            assert_eq!(answer.value.as_str(), value);
            assert_eq!(answer.source, Source::Host);
            assert!(!answer.chosen());
        }
        // The staging default follows the host's state folder.
        assert_eq!(r.staging.value.as_str(), "/srv/meta/tapectl/staging");
        assert_eq!(r.staging.source, Source::Default);
        assert_eq!(r.operator.value.as_str(), "archivist");
        assert_eq!(r.backup_keep.value.get(), 30);
        // The raise the host turned off stays off.
        assert_eq!(r.tape_priority.value, TapePriority::OFF);
        assert_eq!(r.tape_priority.nice_source, Source::Host);
        let sudo = r.operator_sudo.clone().unwrap();
        assert_eq!((sudo.value, sudo.source), (false, Source::Host));
        assert_eq!(r.on_host, host);

        let r = resolve(&SystemFlags::default(), "backup-dir = \"/srv/other\"\n").unwrap();
        assert_eq!(r.backup_dir.value.as_str(), "/srv/other");
        assert_eq!(r.backup_dir.source, Source::File);
        assert_eq!(r.on_host.backup_dir.as_deref(), Some("/srv/backup"));
        let flags = SystemFlags {
            backup_dir: Some("/srv/flag".into()),
            tape_nice: Some("-5".into()),
            ..SystemFlags::default()
        };
        let r = resolve(&flags, "backup-dir = \"/srv/other\"\n").unwrap();
        assert_eq!(r.backup_dir.source, Source::Flag);
        // Turned on again, the raise takes ionice's default, not the empty
        // text the host kept while it was off.
        assert_eq!(r.tape_priority.value.ionice_text(), "-c2 -n0");
        assert_eq!(
            (r.tape_priority.nice_source, r.tape_priority.ionice_source),
            (Source::Flag, Source::Default)
        );

        // The host's state folder is the one a backup may not be inside.
        let flags = SystemFlags {
            backup_dir: Some("/srv/meta/tapectl/backups".into()),
            ..SystemFlags::default()
        };
        assert!(matches!(
            resolve(&flags, ""),
            Err(AnswersError::Value(ValueError::BackupInsideState { .. }))
        ));
    }

    #[test]
    fn a_value_on_the_host_is_checked_like_any_other() {
        for text in [
            "TAPECTL_BACKUP_DIR=relative\n",
            "TAPECTL_BACKUP_KEEP=many\n",
        ] {
            let host = OnHost::read(&ArchiveState::default(), Some(text));
            let err = Resolved::resolve(
                &SystemFlags::default(),
                None,
                &host,
                &SystemPlaces::host(),
                "mikmorg",
            )
            .unwrap_err();
            let AnswersError::Value(value) = err else {
                panic!("{text}: {err:?}")
            };
            assert!(value.flag().contains("as this host has it"), "{value}");
        }
    }

    #[test]
    fn a_secret_key_in_the_file_is_refused_and_no_line_of_it_is_shown() {
        const SECRET: &str = "AGE-SECRET-KEY-PQ-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ";
        for text in [
            format!("escrow-public-key = \"{SECRET}\"\n"),
            format!("escrow-public-key = {SECRET}\n"),
            format!("{SECRET} = 1\n"),
            format!("# {SECRET}\nstate = 7\n"),
        ] {
            let err = parse(&text).unwrap_err();
            assert_eq!(err, AnswersError::SecretInFile { file: file() });
            assert!(!format!("{err} {err:?}").contains("PQ-1Q"));
        }
        // The same on the command line, in a flag no path type reads first.
        let flags = SystemFlags {
            collection: Some(SECRET.into()),
            ..SystemFlags::default()
        };
        assert!(matches!(
            resolve(&flags, ""),
            Err(AnswersError::Value(ValueError::SecretKey { .. }))
        ));
    }

    /// The guarantees ledger's G14.
    #[test]
    fn an_escrow_key_no_tape_could_use_is_refused_before_the_first_step() {
        let check = |value: String| {
            let flags = SystemFlags {
                escrow_public_key: Some(value),
                ..SystemFlags::default()
            };
            resolve(&flags, "").unwrap().check_escrow_key()
        };
        let refused = |value: String| match check(value) {
            Err(AnswersError::EscrowKeyInvalid { origin, .. }) => {
                assert_eq!(origin, "--escrow-public-key")
            }
            other => panic!("{other:?}"),
        };
        let good = crate::crypto::keys::generate_keypair().public_key;
        let tmp = tempfile::TempDir::new().unwrap();
        let file = |name: &str, text: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_string_lossy().into_owned()
        };
        assert_eq!(check(good.clone()).unwrap(), EscrowKeyCheck::Good);
        assert_eq!(
            check(file("good.pub", &format!("{good}\n"))).unwrap(),
            EscrowKeyCheck::Good
        );
        // X25519, a key cut short, a file that is not there, one with no key.
        let x25519 = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";
        refused(x25519.into());
        refused(file("x25519.pub", x25519));
        refused(good[..good.len() - 4].to_string());
        refused(tmp.path().join("absent").to_string_lossy().into_owned());
        refused(file("empty.pub", ""));
        // No key to adopt, nothing to check.
        let none = resolve(&SystemFlags::default(), "").unwrap();
        assert_eq!(none.check_escrow_key().unwrap(), EscrowKeyCheck::NoKey);
        // A file this account may not read is `init`'s to judge.
        if nix::unistd::geteuid().is_root() {
            eprintln!("SKIPPED: root reads every file, so no file is unreadable");
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let closed = file("closed.pub", &good);
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(
            check(closed).unwrap(),
            EscrowKeyCheck::LeftToInit(_)
        ));
    }

    /// Resolve `flags` over the answers in `text` (none when empty) on a
    /// real host's places, as the login `mikmorg`.
    fn resolve(flags: &SystemFlags, text: &str) -> Result<Resolved, AnswersError> {
        let path = checked("/etc/tapectl/host.toml");
        let answers = (!text.is_empty()).then(|| parse(text).unwrap());
        Resolved::resolve(
            flags,
            answers.as_ref().map(|a| (&path, a)),
            &OnHost::default(),
            &SystemPlaces::host(),
            "mikmorg",
        )
    }

    /// An answers file with every key.
    fn full() -> Answers {
        Answers {
            operator_login: Some("mikmorg".into()),
            state: Some("/srv/state".into()),
            logs: Some("/srv/logs".into()),
            operator_sudo: Some(true),
            adopt_keys_from: Some("/root/keys".into()),
            tape_nice: Some(NumberOrText::Number(-10)),
            tape_ionice: Some("-c2 -n0".into()),
            post_warning_bytes: Some(NumberOrText::Text("99008M".into())),
            staging_jobs: Some(2),
            verify_interval_days: Some(365),
            contender_process: Some(vec!["cargo".into()]),
            tar: Some("/usr/local/bin/tar".into()),
            kit_out: Some("/srv/kit".into()),
            rehearse_work: Some("/srv/rehearsal".into()),
            backup_keep: Some(14),
            staging: Some("/srv/staging".into()),
            device: Some("/dev/tape/by-id/scsi-X-nst".into()),
            generation: Some("LTO-6".into()),
            operator: Some("mikmorg".into()),
            escrow_public_key: Some("/etc/tapectl/escrow.pub".into()),
            backup_dir: Some("/srv/backup".into()),
            no_timers: Some(false),
            requires_mount: vec!["/srv/state".into()],
            location: vec![LocationAnswer {
                name: "rack".into(),
                description: Some("the shelf".into()),
            }],
            tenant: vec![TenantAnswer {
                name: "family".into(),
                description: Some("keepsakes".into()),
            }],
            collection: vec![CollectionAnswer {
                name: "keepsake".into(),
                root: "/srv/keepsake".into(),
                tenant: Some("family".into()),
                unit_depth: Some(1),
            }],
        }
    }

    #[test]
    fn the_key_list_is_exactly_what_the_file_reads() {
        // Every key the struct reads is in the list the unknown-key refusal
        // goes by, and the reverse: the two cannot drift.
        let text = toml::to_string(&full()).unwrap();
        let table: toml::Table = text.parse().unwrap();
        let written: BTreeSet<&str> = table.keys().map(String::as_str).collect();
        let listed: BTreeSet<&str> = KEYS.iter().copied().collect();
        assert_eq!(written, listed);
        assert_eq!(listed.len(), KEYS.len(), "no key is listed twice");
        for (list, allowed) in LIST_KEYS {
            let item = table[list].as_array().unwrap()[0].as_table().unwrap();
            let written: BTreeSet<&str> = item.keys().map(String::as_str).collect();
            let listed: BTreeSet<&str> = allowed.iter().copied().collect();
            assert_eq!(written, listed, "[[{list}]]");
        }
        // And the file reads back as it was written.
        assert_eq!(parse(&text).unwrap(), full());
        // No consent key and no flag of one run is a key.
        for (refused, _) in CONSENT_KEYS.iter().chain(NOT_FILE_KEYS.iter()) {
            assert!(!KEYS.contains(refused), "{refused}");
        }
    }

    #[test]
    fn an_empty_file_answers_nothing() {
        assert_eq!(parse("").unwrap(), Answers::default());
        assert_eq!(parse("# only a comment\n").unwrap(), Answers::default());
    }

    #[test]
    fn lists_are_real_lists() {
        let answers = parse(
            r#"
contender-process = ["cargo", "java"]
tape-nice = -10
post-warning-bytes = "99008M"

[[tenant]]
name = "parents"
description = "the second ring"

[[tenant]]
name = "family"

[[location]]
name = "rack"

[[collection]]
name = "keepsake"
root = "/srv/keepsake"
tenant = "family"
unit-depth = 2
"#,
        )
        .unwrap();
        assert_eq!(
            answers.contender_process.as_deref(),
            Some(&["cargo".to_string(), "java".to_string()][..])
        );
        assert_eq!(answers.tape_nice, Some(NumberOrText::Number(-10)));
        assert_eq!(
            answers.post_warning_bytes,
            Some(NumberOrText::Text("99008M".into()))
        );
        let names: Vec<&str> = answers.tenant.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["parents", "family"]);
        assert_eq!(
            answers.tenant[0].description.as_deref(),
            Some("the second ring")
        );
        assert_eq!(answers.location[0].name, "rack");
        assert_eq!(answers.collection[0].unit_depth, Some(2));
        assert_eq!(
            parse("[[collection]]\nname = \"k\"\nroot = \"/k\"\n")
                .unwrap()
                .collection[0]
                .unit_depth,
            None
        );
    }

    #[test]
    fn an_unknown_key_is_refused_naming_the_key_and_the_file() {
        for (text, key) in [
            ("backup_dir = \"/srv/b\"\n", "backup_dir"),
            ("backupdir = \"/srv/b\"\n", "backupdir"),
            ("state = \"/s\"\nlabel = \"L6-0001\"\n", "label"),
            ("contender-processes = [\"java\"]\n", "contender-processes"),
            ("contender_process = [\"java\"]\n", "contender_process"),
            ("no-operator-sudo = true\n", "no-operator-sudo"),
            ("[paths]\nstate = \"/s\"\n", "paths"),
            (
                "[[tenant]]\nname = \"a\"\ndescripton = \"x\"\n",
                "tenant.descripton",
            ),
            (
                "[[collection]]\nname = \"k\"\nroot = \"/k\"\nunit_depth = 1\n",
                "collection.unit_depth",
            ),
            (
                "[[location]]\nname = \"a\"\nkind = \"shelf\"\n",
                "location.kind",
            ),
        ] {
            let err = parse(text).unwrap_err();
            assert_eq!(
                err,
                AnswersError::UnknownKey {
                    file: file(),
                    key: key.to_string()
                },
                "{text}"
            );
            let said = err.to_string();
            assert!(
                said.contains(key) && said.contains("/etc/tapectl/host.toml"),
                "{said}"
            );
        }
        // Positive control: the same shapes with the right keys are read.
        assert!(parse("backup-dir = \"/srv/b\"\n").is_ok());
        assert!(parse("[[tenant]]\nname = \"a\"\ndescription = \"x\"\n").is_ok());
    }

    #[test]
    fn a_consent_key_in_a_file_is_refused_by_name_with_the_reason() {
        for (text, key) in [
            ("mint-escrow = true\n", "mint-escrow"),
            ("mint-escrow = false\n", "mint-escrow"),
            ("mint_escrow = true\n", "mint-escrow"),
            ("no-escrow = true\n", "no-escrow"),
            ("no_escrow = false\n", "no-escrow"),
            ("rehearse-serial = \"EW7VWMVKF6\"\n", "rehearse-serial"),
            (
                "state = \"/s\"\nrehearse_serial = \"X\"\n",
                "rehearse-serial",
            ),
        ] {
            let err = parse(text).unwrap_err();
            let AnswersError::ConsentInFile {
                file: named,
                key: refused,
                why,
            } = &err
            else {
                panic!("{text}: {err:?}");
            };
            assert_eq!((named, refused.as_str()), (&file(), key));
            assert!(why.contains(&format!("--{key}")), "{why}");
            assert!(err.to_string().contains("/etc/tapectl/host.toml"));
        }
    }

    #[test]
    fn a_flag_of_one_run_in_a_file_is_refused_by_name_with_what_to_do() {
        for (text, key, instead) in [
            ("system = true\n", "system", "setup --system"),
            ("answers = \"/etc/x.toml\"\n", "answers", "--answers FILE"),
            ("through = \"keys\"\n", "through", "--through STEP"),
            (
                "collection-root = \"/srv/k\"\n",
                "collection-root",
                "[[collection]]",
            ),
            (
                "collection_root = \"/srv/k\"\n",
                "collection-root",
                "[[collection]]",
            ),
        ] {
            let err = parse(text).unwrap_err();
            let AnswersError::NotAFileKey {
                file: named,
                key: refused,
                instead: said,
            } = &err
            else {
                panic!("{text}: {err:?}");
            };
            assert_eq!((named, refused.as_str()), (&file(), key));
            assert!(said.contains(instead), "{said}");
        }
    }

    #[test]
    fn text_that_is_not_toml_and_a_value_of_the_wrong_kind_are_told_apart() {
        assert!(matches!(
            parse("state = /srv/state\n"),
            Err(AnswersError::Syntax { file: f, .. }) if f == file()
        ));
        for wrong in [
            "staging-jobs = \"two\"\n",
            "operator-sudo = \"yes\"\n",
            "contender-process = \"java\"\n",
            "backup-keep = \"14\"\n",
            "state = 7\n",
            "tenant = \"family\"\n",
            "[[collection]]\nname = \"k\"\n",
        ] {
            assert!(
                matches!(
                    parse(wrong),
                    Err(AnswersError::Invalid { file: f, .. }) if f == file()
                ),
                "{wrong}: {:?}",
                parse(wrong)
            );
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_its_own_refusal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let absent = tmp.path().join("absent.toml");
        assert!(matches!(
            Answers::load(&absent),
            Err(AnswersError::Unreadable { file, .. }) if file == absent
        ));
        let there = tmp.path().join("there.toml");
        std::fs::write(&there, "state = \"/srv/state\"\n").unwrap();
        assert_eq!(
            Answers::load(&there).unwrap().state.as_deref(),
            Some("/srv/state")
        );
    }

    #[test]
    fn with_no_flag_and_no_file_every_value_is_the_plans_default() {
        let r = resolve(&SystemFlags::default(), "").unwrap();
        assert_eq!(r.answers_file, None);
        let defaulted = |a: &Answer<CheckedPath>| (a.value.to_string(), a.source);
        assert_eq!(
            defaulted(&r.state),
            ("/var/lib/tapectl".to_string(), Source::Default)
        );
        assert_eq!(
            defaulted(&r.logs),
            ("/var/log/tapectl".to_string(), Source::Default)
        );
        assert_eq!(
            defaulted(&r.staging),
            ("/var/lib/tapectl/staging".to_string(), Source::Default)
        );
        assert_eq!(
            defaulted(&r.backup_dir),
            ("/var/backups/tapectl".to_string(), Source::Default)
        );
        assert_eq!(
            defaulted(&r.kit_out),
            ("/var/cache/tapectl/heir-kit".to_string(), Source::Default)
        );
        assert_eq!(
            defaulted(&r.rehearse_work),
            ("/var/cache/tapectl/rehearsal".to_string(), Source::Default)
        );
        assert!(!r.state.chosen());
        assert_eq!(
            (r.backup_keep.value.get(), r.backup_keep.source),
            (14, Source::Default)
        );
        assert!(!r.no_escrow);
        assert_eq!(r.through, None);
        assert_eq!(r.operator_login.value.as_str(), "mikmorg");
        assert_eq!(r.operator.value.as_str(), "mikmorg");
        assert_eq!(r.tape_priority.value.nice_text(), "-10");
        assert_eq!(r.tape_priority.value.ionice_text(), "-c2 -n0");
        assert_eq!(
            (r.tape_priority.nice_source, r.tape_priority.ionice_source),
            (Source::Default, Source::Default)
        );
        let places: Vec<&str> = r.locations.value.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(places, ["home", "offsite"]);
        assert_eq!(r.locations.source, Source::Default);
        // What has no default is not answered.
        assert_eq!(r.operator_sudo, None);
        assert_eq!(r.adopt_keys_from, None);
        assert_eq!(r.device, None);
        assert_eq!(r.generation, None);
        assert_eq!(r.post_warning_bytes, None);
        assert_eq!(r.staging_jobs, None);
        assert_eq!(r.verify_interval_days, None);
        assert_eq!(r.contender_processes, None);
        assert_eq!(r.tar, None);
        assert_eq!(r.escrow_public_key, None);
        assert!(!r.mint_escrow && !r.no_timers);
        assert_eq!(r.rehearse_serial, None);
        // A fresh install configures no collection and no tenant but the
        // operator.
        assert!(r.collections.value.is_empty() && r.tenants.is_empty());
        assert_eq!(r.collections.source, Source::Default);
    }

    #[test]
    fn the_default_places_follow_the_root_prefix_and_staging_follows_the_state() {
        let places = SystemPlaces::under("/tmp/stand-in");
        let r = Resolved::resolve(
            &SystemFlags::default(),
            None,
            &OnHost::default(),
            &places,
            "mikmorg",
        )
        .unwrap();
        assert_eq!(r.state.value.as_str(), "/tmp/stand-in/var/lib/tapectl");
        assert_eq!(r.logs.value.as_str(), "/tmp/stand-in/var/log/tapectl");
        let flags = SystemFlags {
            state: Some("/srv/archive_meta/tapectl".into()),
            ..Default::default()
        };
        let r = resolve(&flags, "").unwrap();
        assert_eq!(
            r.staging.value.as_str(),
            "/srv/archive_meta/tapectl/staging"
        );
        assert_eq!(r.staging.source, Source::Default);
        assert!(r.state.chosen());
    }

    #[test]
    fn a_flag_wins_over_the_file_and_the_file_over_the_default() {
        let text = r#"
state = "/srv/file-state"
logs = "/srv/file-logs"
tape-nice = 5
staging-jobs = 2
operator-sudo = false
no-timers = true
backup-keep = 30
contender-process = ["cargo", "java"]
[[location]]
name = "file-rack"
"#;
        let flags = SystemFlags {
            state: Some("/srv/flag-state".into()),
            staging_jobs: Some(4),
            operator_sudo: Some(true),
            tape_ionice: Some("-c3".into()),
            contender_process: vec!["docker".into()],
            location: vec!["flag-rack".into(), "flag-offsite".into()],
            ..Default::default()
        };
        let r = resolve(&flags, text).unwrap();
        assert_eq!(
            (r.state.value.as_str(), r.state.source),
            ("/srv/flag-state", Source::Flag)
        );
        assert_eq!(
            (r.logs.value.as_str(), r.logs.source),
            ("/srv/file-logs", Source::File)
        );
        assert_eq!(r.backup_dir.source, Source::Default);
        assert_eq!(
            (r.backup_keep.value.get(), r.backup_keep.source),
            (30, Source::File)
        );
        let jobs = r.staging_jobs.unwrap();
        assert_eq!((jobs.value.get(), jobs.source), (4, Source::Flag));
        assert_eq!(
            r.operator_sudo,
            Some(Answer {
                value: true,
                source: Source::Flag
            })
        );
        // The nice value is the file's, the ionice the flag's, and each says
        // so: under --yes a flag consents to its own value alone (#502).
        assert_eq!(r.tape_priority.value.nice(), Some(5));
        assert_eq!(r.tape_priority.value.ionice_text(), "-c3");
        assert_eq!(r.tape_priority.nice_source, Source::File);
        assert_eq!(r.tape_priority.ionice_source, Source::Flag);
        let contenders = r.contender_processes.unwrap();
        assert_eq!(contenders.source, Source::Flag);
        assert_eq!(contenders.value.len(), 1);
        assert_eq!(contenders.value[0].as_str(), "docker");
        let places: Vec<&str> = r.locations.value.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(places, ["flag-rack", "flag-offsite"]);
        assert!(r.no_timers, "the file's no-timers stands");
        assert_eq!(
            r.answers_file.as_ref().map(CheckedPath::as_str),
            Some("/etc/tapectl/host.toml")
        );

        // The file alone.
        let r = resolve(&SystemFlags::default(), text).unwrap();
        assert_eq!(r.state.source, Source::File);
        assert_eq!(r.staging.value.as_str(), "/srv/file-state/staging");
        assert_eq!(r.staging_jobs.unwrap().value.get(), 2);
        assert!(!r.operator_sudo.unwrap().value);
        assert_eq!(r.tape_priority.nice_source, Source::File);
        assert_eq!(r.tape_priority.ionice_source, Source::Default);
        assert_eq!(r.contender_processes.unwrap().value.len(), 2);
        assert_eq!(r.locations.source, Source::File);
    }

    #[test]
    fn an_empty_nice_in_the_file_turns_the_raise_off() {
        let r = resolve(&SystemFlags::default(), "tape-nice = \"\"\n").unwrap();
        assert_eq!(r.tape_priority.value, TapePriority::OFF);
        assert_eq!(r.tape_priority.nice_source, Source::File);
    }

    #[test]
    fn a_refused_value_names_the_flag_or_the_files_key() {
        let flag = resolve(
            &SystemFlags {
                state: Some("srv/state".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap_err();
        assert_eq!(
            flag,
            AnswersError::Value(ValueError::NotAbsolute {
                flag: "--state".into(),
                value: "srv/state".into()
            })
        );
        let in_file = resolve(&SystemFlags::default(), "logs = \"/srv/my logs\"\n").unwrap_err();
        assert_eq!(
            in_file,
            AnswersError::Value(ValueError::Whitespace {
                flag: "`logs` in /etc/tapectl/host.toml".into(),
                value: "/srv/my logs".into()
            })
        );
        let ionice = resolve(&SystemFlags::default(), "tape-ionice = \"-c9 -n0\"\n").unwrap_err();
        assert!(matches!(
            ionice,
            AnswersError::Value(ValueError::IoniceClass { flag, .. })
                if flag == "`tape-ionice` in /etc/tapectl/host.toml"
        ));
        for (text, wanted) in [
            ("staging-jobs = 0\n", "staging-jobs"),
            ("verify-interval-days = 0\n", "verify-interval-days"),
            ("generation = \"DLT\"\n", "generation"),
            ("post-warning-bytes = 0\n", "post-warning-bytes"),
            ("operator = \"a/b\"\n", "operator"),
            ("operator-login = \"mik morg\"\n", "operator-login"),
            ("tar = \"tar\"\n", "tar"),
            ("device = \"nst0\"\n", "device"),
            ("contender-process = [\"two words\"]\n", "contender-process"),
            ("backup-keep = 0\n", "backup-keep"),
            ("adopt-keys-from = \"keys\"\n", "adopt-keys-from"),
            ("[[tenant]]\nname = \"a/b\"\n", "tenant.name"),
            ("[[location]]\nname = \"a,b\"\n", "location.name"),
            (
                "[[location]]\nname = \"a\"\ndescription = \"x\\ny\"\n",
                "location.description",
            ),
            (
                "[[collection]]\nname = \"2019\"\nroot = \"/k\"\n",
                "collection.name",
            ),
            (
                "[[collection]]\nname = \"k\"\nroot = \"k\"\n",
                "collection.root",
            ),
            (
                "[[collection]]\nname = \"k\"\nroot = \"/k\"\ntenant = \"..\"\n",
                "collection.tenant",
            ),
        ] {
            let err = resolve(&SystemFlags::default(), text).unwrap_err();
            let AnswersError::Value(value) = &err else {
                panic!("{text}: {err:?}");
            };
            assert_eq!(
                value.flag(),
                format!("`{wanted}` in /etc/tapectl/host.toml"),
                "{text}"
            );
        }
        // A default that cannot stand is named as the default.
        let err = Resolved::resolve(
            &SystemFlags::default(),
            None,
            &OnHost::default(),
            &SystemPlaces::host(),
            "",
        )
        .unwrap_err();
        assert_eq!(
            err,
            AnswersError::Value(ValueError::Empty {
                flag: "--operator-login (its default)".into()
            })
        );
    }

    #[test]
    fn a_backup_folder_in_the_state_folder_is_refused_before_anything_is_made() {
        let err = resolve(
            &SystemFlags {
                backup_dir: Some("/var/lib/tapectl/backups".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap_err();
        assert_eq!(
            err,
            AnswersError::Value(ValueError::BackupInsideState {
                flag: "--backup-dir".into(),
                value: "/var/lib/tapectl/backups".into(),
                state: "/var/lib/tapectl".into()
            })
        );
        // The file's state with the default backup folder inside it.
        let err = resolve(&SystemFlags::default(), "state = \"/var/backups\"\n").unwrap_err();
        assert!(matches!(
            err,
            AnswersError::Value(ValueError::BackupInsideState { flag, .. })
                if flag == "--backup-dir (its default)"
        ));
        // The neighbour: beside it.
        assert!(resolve(
            &SystemFlags {
                backup_dir: Some("/var/lib/tapectl-backups".into()),
                ..Default::default()
            },
            ""
        )
        .is_ok());
    }

    #[test]
    fn the_escrow_key_in_a_file_is_a_path_never_a_key() {
        let err = resolve(
            &SystemFlags::default(),
            "escrow-public-key = \"age1pq1qqqsz3xk0\"\n",
        )
        .unwrap_err();
        assert_eq!(err, AnswersError::EscrowKeyNotAPath { file: file() });
        let r = resolve(
            &SystemFlags::default(),
            "escrow-public-key = \"/etc/tapectl/escrow.pub\"\n",
        )
        .unwrap();
        assert_eq!(
            r.escrow_public_key.unwrap().value.as_str(),
            "/etc/tapectl/escrow.pub"
        );
        // On the command line a key may be typed out.
        let r = resolve(
            &SystemFlags {
                escrow_public_key: Some("age1pq1qqqsz3xk0".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap();
        assert_eq!(
            r.escrow_public_key.unwrap().value,
            EscrowKey::Literal("age1pq1qqqsz3xk0".into())
        );
    }

    #[test]
    fn consent_is_the_command_lines_and_minting_beside_adopting_is_refused() {
        let flags = SystemFlags {
            mint_escrow: true,
            rehearse_serial: Some("EW7VWMVKF6".into()),
            ..Default::default()
        };
        let r = resolve(&flags, "").unwrap();
        assert!(r.mint_escrow);
        assert_eq!(r.rehearse_serial.unwrap().as_str(), "EW7VWMVKF6");

        let err = resolve(&flags, "escrow-public-key = \"/etc/tapectl/escrow.pub\"\n").unwrap_err();
        assert_eq!(
            err,
            AnswersError::EscrowAnswersDisagree {
                one: "`escrow-public-key` in /etc/tapectl/host.toml".into(),
                other: "--mint-escrow".into()
            }
        );
        // Going without is the third answer, and it stands alone too.
        let none = SystemFlags {
            no_escrow: true,
            ..Default::default()
        };
        let r = resolve(&none, "").unwrap();
        assert!(r.no_escrow && !r.mint_escrow && r.escrow_public_key.is_none());
        let err = resolve(
            &SystemFlags {
                no_escrow: true,
                mint_escrow: true,
                ..Default::default()
            },
            "",
        )
        .unwrap_err();
        assert_eq!(
            err,
            AnswersError::EscrowAnswersDisagree {
                one: "--mint-escrow".into(),
                other: "--no-escrow".into()
            }
        );
        let err = resolve(
            &SystemFlags {
                no_escrow: true,
                escrow_public_key: Some("/etc/tapectl/escrow.pub".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap_err();
        assert_eq!(
            err,
            AnswersError::EscrowAnswersDisagree {
                one: "--escrow-public-key".into(),
                other: "--no-escrow".into()
            }
        );
        // --through is carried as given; the driver knows the steps' names.
        let r = resolve(
            &SystemFlags {
                through: Some("keys".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap();
        assert_eq!(r.through.unwrap().as_str(), "keys");
        let err = resolve(
            &SystemFlags {
                rehearse_serial: Some("--force".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AnswersError::Value(ValueError::LeadingDash { flag, .. }) if flag == "--rehearse-serial"
        ));
    }

    #[test]
    fn the_command_line_names_one_collection_and_its_tenant() {
        let flags = SystemFlags {
            collection_root: Some("/media/My Photos".into()),
            collection: Some("photos".into()),
            tenant: Some("family".into()),
            ..Default::default()
        };
        // The file's collections give way; its tenants stay, and the flag's
        // is not added twice.
        let text = "[[tenant]]\nname = \"parents\"\n[[tenant]]\nname = \"family\"\n\
                    description = \"keepsakes\"\n\
                    [[collection]]\nname = \"keepsake\"\nroot = \"/srv/keepsake\"\n";
        let r = resolve(&flags, text).unwrap();
        assert_eq!(r.collections.source, Source::Flag);
        assert_eq!(r.collections.value.len(), 1);
        let c = &r.collections.value[0];
        assert_eq!(
            (
                c.name.as_str(),
                c.root.as_str(),
                c.tenant.as_ref().map(TenantName::as_str),
                c.unit_depth
            ),
            ("photos", "/media/My Photos", Some("family"), 1)
        );
        let tenants: Vec<&str> = r.tenants.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tenants, ["parents", "family"]);
        assert_eq!(
            r.tenants[1].description.as_ref().map(Description::as_str),
            Some("keepsakes")
        );

        // With no name the folder's is taken; with no tenant, the operator.
        let r = resolve(
            &SystemFlags {
                collection_root: Some("/media/photos".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap();
        let c = &r.collections.value[0];
        assert_eq!((c.name.as_str(), &c.tenant), ("photos", &None));
        assert!(r.tenants.is_empty());

        // A tenant the file does not name is added after the file's.
        let r = resolve(
            &SystemFlags {
                tenant: Some("friends".into()),
                ..Default::default()
            },
            "[[tenant]]\nname = \"parents\"\n",
        )
        .unwrap();
        let tenants: Vec<&str> = r.tenants.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tenants, ["parents", "friends"]);

        // The file's collections, when the command line names none.
        let r = resolve(&SystemFlags::default(), text).unwrap();
        assert_eq!(r.collections.source, Source::File);
        let c = &r.collections.value[0];
        assert_eq!(
            (c.name.as_str(), c.root.as_str(), &c.tenant, c.unit_depth),
            ("keepsake", "/srv/keepsake", &None, 1)
        );
    }

    #[test]
    fn a_collection_named_with_no_root_is_refused() {
        let err = resolve(
            &SystemFlags {
                collection: Some("photos".into()),
                ..Default::default()
            },
            "[[collection]]\nname = \"keepsake\"\nroot = \"/srv/keepsake\"\n",
        )
        .unwrap_err();
        assert_eq!(
            err,
            AnswersError::CollectionWithoutRoot {
                name: "photos".into()
            }
        );
        assert!(err.to_string().contains("--collection-root"));
        // A root with no name of its own and no --collection.
        let err = resolve(
            &SystemFlags {
                collection_root: Some("/".into()),
                ..Default::default()
            },
            "",
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AnswersError::Value(ValueError::CollectionName { .. })
        ));
    }

    #[test]
    fn a_name_given_twice_in_a_list_is_refused() {
        for (text, what, name) in [
            (
                "[[tenant]]\nname = \"family\"\n[[tenant]]\nname = \"family\"\n",
                "tenant",
                "family",
            ),
            (
                "[[location]]\nname = \"rack\"\n[[location]]\nname = \" rack \"\n",
                "location",
                "rack",
            ),
            (
                "[[collection]]\nname = \"k\"\nroot = \"/a\"\n\
                 [[collection]]\nname = \"k\"\nroot = \"/b\"\n",
                "collection",
                "k",
            ),
        ] {
            let err = resolve(&SystemFlags::default(), text).unwrap_err();
            assert_eq!(
                err,
                AnswersError::DuplicateName {
                    what: what.into(),
                    name: name.into(),
                    origin: format!("`{what}` in /etc/tapectl/host.toml")
                },
                "{text}"
            );
        }
        let err = resolve(
            &SystemFlags {
                location: vec!["home".into(), "home".into()],
                ..Default::default()
            },
            "",
        )
        .unwrap_err();
        assert_eq!(
            err,
            AnswersError::DuplicateName {
                what: "location".into(),
                name: "home".into(),
                origin: "--location".into()
            }
        );
    }

    #[test]
    fn the_answers_argument_is_none_or_a_file_made_absolute() {
        let cwd = Path::new("/home/mikmorg/git/tapectl");
        let arg = |flag: Option<&str>| AnswersArg::from_flag(flag, cwd);
        assert_eq!(arg(None).unwrap(), AnswersArg::NotGiven);
        assert_eq!(arg(Some("none")).unwrap(), AnswersArg::None);
        assert_eq!(
            arg(Some("/etc/tapectl/home2.toml")).unwrap(),
            AnswersArg::File(checked("/etc/tapectl/home2.toml"))
        );
        assert_eq!(
            arg(Some("contrib/hosts/home2.toml")).unwrap(),
            AnswersArg::File(checked(
                "/home/mikmorg/git/tapectl/contrib/hosts/home2.toml"
            ))
        );
        assert_eq!(
            arg(Some("./none")).unwrap(),
            AnswersArg::File(checked("/home/mikmorg/git/tapectl/none"))
        );
        assert_eq!(
            arg(Some("../hosts/./home2.toml")).unwrap(),
            AnswersArg::File(checked("/home/mikmorg/git/hosts/home2.toml"))
        );
        assert_eq!(
            arg(Some("")),
            Err(AnswersError::Value(ValueError::Empty {
                flag: "--answers".into()
            }))
        );
        // A path the defaults file could not carry is refused, by its flag.
        assert!(matches!(
            arg(Some("my answers.toml")),
            Err(AnswersError::Value(ValueError::Whitespace { flag, .. })) if flag == "--answers"
        ));
    }

    #[test]
    fn the_recorded_path_is_read_from_the_defaults_file() {
        let text = "TAPECTL_BACKUP_DIR=/var/backups/tapectl\nTAPECTL_BACKUP_KEEP=14\n\
                    TAPECTL_TAPE_NICE=-10\nTAPECTL_TAPE_IONICE=-c2 -n0\n\
                    TAPECTL_SETUP_ANSWERS=/etc/tapectl/home2.toml\n";
        assert_eq!(
            recorded_answers(text).as_deref(),
            Some("/etc/tapectl/home2.toml")
        );
        assert_eq!(recorded_answers("TAPECTL_BACKUP_KEEP=14\n"), None);
        assert_eq!(recorded_answers(""), None);
        assert_eq!(recorded_answers("TAPECTL_SETUP_ANSWERS=\n"), None);
        assert_eq!(
            defaults_value(text, "TAPECTL_BACKUP_KEEP").as_deref(),
            Some("14")
        );
        assert_eq!(
            defaults_value(text, "TAPECTL_TAPE_IONICE").as_deref(),
            Some("-c2 -n0")
        );
        assert_eq!(defaults_value(text, "TAPECTL_OPERATOR_SUDO"), None);
        // A comment, and a name that only begins the same, are not it; the
        // last line that sets it is.
        assert_eq!(
            recorded_answers(
                "# TAPECTL_SETUP_ANSWERS=/old.toml\nTAPECTL_SETUP_ANSWERS_OLD=/x.toml\n\
                 TAPECTL_SETUP_ANSWERS=/a.toml\nTAPECTL_SETUP_ANSWERS=/b.toml\n"
            )
            .as_deref(),
            Some("/b.toml")
        );
    }

    #[test]
    fn a_host_that_recorded_its_answers_file_is_not_set_up_without_it() {
        let recorded = Some("/etc/tapectl/home2.toml");
        let given = AnswersArg::File(checked("/srv/other.toml"));
        // No --answers on a host that recorded one: refused, naming it.
        let err = recorded_answers_rule(recorded, &AnswersArg::NotGiven).unwrap_err();
        assert_eq!(
            err,
            AnswersError::RecordedAnswersNotGiven {
                recorded: "/etc/tapectl/home2.toml".into()
            }
        );
        let said = err.to_string();
        assert!(
            said.contains("--answers /etc/tapectl/home2.toml") && said.contains("--answers none"),
            "{said}"
        );
        // Every other case goes on.
        assert_eq!(
            recorded_answers_rule(recorded, &AnswersArg::None),
            Ok(AnswersChoice::NoFile)
        );
        // Another file than the recorded one: go on, and say which it was.
        assert_eq!(
            recorded_answers_rule(recorded, &given),
            Ok(AnswersChoice::File {
                file: checked("/srv/other.toml"),
                replaces: Some("/etc/tapectl/home2.toml".into())
            })
        );
        assert_eq!(
            recorded_answers_rule(
                recorded,
                &AnswersArg::File(checked("/etc/tapectl/home2.toml"))
            ),
            Ok(AnswersChoice::File {
                file: checked("/etc/tapectl/home2.toml"),
                replaces: None
            })
        );
        assert_eq!(
            recorded_answers_rule(None, &AnswersArg::NotGiven),
            Ok(AnswersChoice::NoFile)
        );
        assert_eq!(
            recorded_answers_rule(None, &AnswersArg::None),
            Ok(AnswersChoice::NoFile)
        );
        assert_eq!(
            recorded_answers_rule(None, &given),
            Ok(AnswersChoice::File {
                file: checked("/srv/other.toml"),
                replaces: None
            })
        );
    }

    /// One of the two host files of `contrib/hosts/`, read and resolved as
    /// `setup --system --answers FILE` would.
    fn host_file(name: &str) -> (Answers, Resolved) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("contrib/hosts")
            .join(name);
        let answers = Answers::load(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let recorded = checked(&format!("/etc/tapectl/{name}"));
        let resolved = Resolved::resolve(
            &SystemFlags::default(),
            Some((&recorded, &answers)),
            &OnHost::default(),
            &SystemPlaces::host(),
            "mikmorg",
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        (answers, resolved)
    }

    #[test]
    fn home2s_answers_parse_and_name_its_places() {
        let (answers, r) = host_file("home2.toml");
        // The places of plan 3.2's last table.
        let chosen = |a: &Answer<CheckedPath>| (a.value.to_string(), a.source);
        assert_eq!(
            chosen(&r.state),
            ("/srv/archive_meta/tapectl".to_string(), Source::File)
        );
        assert_eq!(
            chosen(&r.logs),
            ("/srv/archive_meta/tapectl-logs".to_string(), Source::File)
        );
        assert_eq!(
            chosen(&r.staging),
            ("/srv/acache/tapectl/staging".to_string(), Source::File)
        );
        assert_eq!(
            chosen(&r.backup_dir),
            ("/srv/local_backup/tapectl".to_string(), Source::File)
        );
        assert_eq!(
            chosen(&r.rehearse_work),
            ("/srv/acache/tapectl/rehearsal".to_string(), Source::File)
        );
        // The Heir Kit goes where the service user can write it.
        assert_eq!(
            chosen(&r.kit_out),
            ("/var/cache/tapectl/heir-kit".to_string(), Source::Default)
        );
        assert_eq!(
            r.device.unwrap().value.as_str(),
            "/dev/tape/by-id/scsi-HUJ808A5L4-nst"
        );
        assert_eq!(r.generation, None, "read from the drive's model");
        let room = r.post_warning_bytes.unwrap().value;
        assert_eq!((room.as_str(), room.bytes()), ("99008M", 99_008_000_000));
        assert_eq!(r.operator.value.as_str(), "mikmorg");
        assert_eq!(r.tar.unwrap().value.as_str(), "/usr/local/bin/tar");
        assert_eq!(r.staging_jobs.unwrap().value.get(), 2);
        assert_eq!(r.verify_interval_days.unwrap().value.get(), 365);
        let contenders: Vec<String> = r
            .contender_processes
            .unwrap()
            .value
            .iter()
            .map(|w| w.to_string())
            .collect();
        assert_eq!(
            contenders,
            ["cargo", "rustc", "docker", "Runner.Worker", "java"]
        );
        // The priority values.
        assert_eq!(r.tape_priority.value.nice(), Some(-10));
        assert_eq!(r.tape_priority.value.ionice_text(), "-c2 -n0");
        assert_eq!(
            (r.tape_priority.nice_source, r.tape_priority.ionice_source),
            (Source::File, Source::File)
        );
        // Tape 1's shelf first, then where copy 2 goes.
        let places: Vec<(&str, Option<&str>)> = r
            .locations
            .value
            .iter()
            .map(|l| {
                (
                    l.name.as_str(),
                    l.description.as_ref().map(Description::as_str),
                )
            })
            .collect();
        assert_eq!(
            places,
            [
                ("home2-rack", Some("the shelf beside the LTO-6 in home2")),
                ("offsite", Some("copy 2, away from home2")),
            ]
        );
        // Its folders are on three filesystems of their own.
        let mounts: Vec<&str> = r.requires_mounts.iter().map(CheckedPath::as_str).collect();
        assert_eq!(
            mounts,
            ["/srv/archive_meta", "/srv/acache", "/srv/local_backup"]
        );
        let tenants: Vec<&str> = r.tenants.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tenants, ["parents", "family"]);
        assert!(r.tenants.iter().all(|t| t.description.is_some()));
        // No collection (ADR-0012 item 204), no key in git (item 50), no
        // keys adopted (item 41), and nothing that is consent.
        assert!(r.collections.value.is_empty());
        assert_eq!(answers.escrow_public_key, None);
        assert_eq!(r.adopt_keys_from, None);
        assert!(!r.mint_escrow && r.rehearse_serial.is_none() && !r.no_timers);
        // Whether operators get the sudo right is asked of the person.
        assert_eq!(r.operator_sudo, None);
    }

    /// Setup makes a folder's last part only (plan 5.2 step 3), so a folder
    /// whose parent is neither a mount point nor the package's has to be
    /// prepared by hand, and the file says how.
    #[test]
    fn home2s_file_says_how_to_make_each_parent_setup_will_not() {
        let text = include_str!("../../../contrib/hosts/home2.toml");
        let (_, r) = host_file("home2.toml");
        let mut by_hand = BTreeSet::new();
        for answer in [
            &r.state,
            &r.logs,
            &r.staging,
            &r.backup_dir,
            &r.rehearse_work,
        ] {
            let parent = answer.value.as_path().parent().unwrap();
            if !r.requires_mounts.iter().any(|m| m.as_path() == parent) {
                by_hand.insert(parent.to_str().unwrap().to_string());
            }
        }
        assert_eq!(
            by_hand.iter().map(String::as_str).collect::<Vec<_>>(),
            ["/srv/acache/tapectl"]
        );
        for parent in by_hand {
            assert!(
                text.lines()
                    .any(|l| l.contains("sudo install -d") && l.ends_with(&format!(" {parent}"))),
                "{parent}"
            );
        }
    }

    #[test]
    fn the_dev_vms_answers_parse_and_name_its_rehearsal() {
        let (answers, r) = host_file("vm-desk1-mhvtl.toml");
        assert_eq!(r.state.value.as_str(), "/scratch/fr-home");
        assert_eq!(r.logs.value.as_str(), "/scratch/fr-logs");
        assert_eq!(r.staging.value.as_str(), "/scratch/fr-staging");
        assert_eq!(r.backup_dir.value.as_str(), "/scratch/fr-backups");
        assert_eq!(r.kit_out.value.as_str(), "/scratch/fr-kit");
        assert_eq!(r.rehearse_work.value.as_str(), "/scratch/fr-work");
        // An mhvtl drive, never the real one.
        assert_eq!(
            r.device.unwrap().value.as_str(),
            "/dev/tape/by-id/scsi-XYZZY_A1-nst"
        );
        assert_eq!(r.generation.unwrap().value.as_str(), "LTO-8");
        assert_eq!(
            answers.post_warning_bytes, None,
            "mhvtl has no room past its early warning to measure (ADR-0012 item 200)"
        );
        assert_eq!(r.operator.value.as_str(), "mikmorg");
        assert_eq!(r.tar.unwrap().value.as_str(), "/usr/bin/tar");
        assert_eq!(r.tape_priority.value.nice(), Some(-10));
        assert_eq!(r.tape_priority.value.ionice_text(), "-c2 -n0");
        let places: Vec<&str> = r.locations.value.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(places, ["fr-rack", "fr-offsite"]);
        let tenants: Vec<&str> = r.tenants.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tenants, ["parents", "family"]);
        assert_eq!(r.collections.value.len(), 1);
        let c = &r.collections.value[0];
        assert_eq!(
            (
                c.name.as_str(),
                c.root.as_str(),
                c.tenant.as_ref().map(TenantName::as_str),
                c.unit_depth
            ),
            ("keepsake", "/scratch/fr-src/keepsake", Some("family"), 1)
        );
        assert!(!r.mint_escrow && r.rehearse_serial.is_none());
    }
}
