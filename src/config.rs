use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, TapectlError};

/// Best-effort tighten `path` to `mode`. Never fails the caller — a chmod
/// that can't be applied (non-Unix filesystem, path not owned by this
/// process, a backup destination on removable media, etc.) only logs and
/// moves on rather than aborting an otherwise-fine command. Used everywhere
/// under `~/.tapectl` — and on operator-chosen backup destinations — that
/// used to get whatever the process umask handed out (issue #41/#40).
pub fn secure_path(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
        tracing::warn!(
            path = %path.display(),
            mode = format!("{mode:o}"),
            error = %e,
            "could not set restrictive permissions; leaving as-is"
        );
    }
}

/// Best-effort give `path` the group `gid` (issue #393). Like
/// [`secure_path`], never fails the caller: a process that is not a member
/// of the group cannot `chgrp` to it, and that is `config check`'s to say.
pub fn share_with_group(path: &Path, gid: nix::unistd::Gid) {
    if let Err(e) = nix::unistd::chown(path, None, Some(gid)) {
        tracing::warn!(
            path = %path.display(),
            gid = gid.as_raw(),
            error = %e,
            "could not give the [ops] group to this path (is the service user a member?)"
        );
    }
}

/// Give `dir` the group `gid`, and whether it now has it. Fail closed: a
/// `chgrp` that did not happen (the service user is not yet a member of the
/// group) would, with the group bits set, open the directory to whatever
/// group it already has — a shared `users`, say. Only a directory that
/// really is the ops group's gets the group bits.
fn given_to_group(dir: &Path, gid: nix::unistd::Gid) -> bool {
    use std::os::unix::fs::MetadataExt;
    share_with_group(dir, gid);
    std::fs::metadata(dir).is_ok_and(|m| m.gid() == gid.as_raw())
}

/// The tapectl home implied by a `HOME` value, or `None` when `HOME` names
/// nothing usable — unset, or set to the empty string.
///
/// Pure (issue #228): the environment arrives as a parameter so
/// [`crate::startup::resolve_from`] can decide the question without reading
/// `std::env`, which is what makes the whole precedence table unit-testable.
///
/// `OsStr`, not `str`, on purpose. The pre-#228 `std::env::var` turned a
/// non-UTF-8 `HOME` into `Err` and therefore into `/root` — substituting a
/// different archive for one that is perfectly representable as a
/// `PathBuf`. Here it is simply used.
pub fn default_home_from(home_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    home_env
        .filter(|home| !home.is_empty())
        .map(|home| Path::new(home).join(".tapectl"))
}

/// Default tapectl home directory, with `/root/.tapectl` as a last resort.
///
/// **Not the startup path.** Issue #228: guessing `/root` when `HOME` is
/// unset silently pointed a cron, systemd or container invocation at an
/// archive nobody chose, so [`crate::startup::resolve`] refuses instead of
/// calling this. What remains here is the serde default for
/// `[staging] directory` ([`default_staging_dir`]), which is a config
/// *value* and cannot return a `Result`. It stands only for a config built
/// in memory: `init` overwrites it with the real home, and a config read
/// from a file that omits the key gets that file's own default instead
/// ([`Config::place_default_staging`]).
pub fn default_home() -> PathBuf {
    let home_env = std::env::var_os("HOME");
    default_home_from(home_env.as_deref()).unwrap_or_else(|| PathBuf::from("/root/.tapectl"))
}

/// The folder that holds `file`, with `.` for a bare file name.
///
/// Issue #228, finding 4: `Path::new("config.toml").parent()` is `Some("")`,
/// not `None`, and an empty folder renders as nothing in the messages that
/// name it and resolves against the working directory anyway. `""` and `.`
/// name the same folder, so the answer is the same either way.
pub(crate) fn folder_of(file: &Path) -> PathBuf {
    file.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

/// `path` with its links followed, or as given where it cannot be: for
/// asking whether two paths are one folder.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether `a` and `b` are one file. Asked of a file that may not be there,
/// or may be a link to nothing, where no real path tells: the same name in
/// the same real folder is the same file too.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || real_path(a) == real_path(b)
        || (a.file_name() == b.file_name() && real_path(&folder_of(a)) == real_path(&folder_of(b)))
}

/// `[paths]`: where the rest of an archive is when it is not all beside its
/// `config.toml` (2.6.0, ADR-0012 item 372; `docs/design/v2.6-install-plan.md`
/// 3.1). A config without the table has everything beside it, as every
/// config before 2.6.0 has. Both keys are optional and both are absolute
/// paths: the table is read for every account and from every working
/// directory, so a relative value would name a different archive each time
/// ([`PathsConfig::validate`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathsConfig {
    /// The state folder: `tapectl.db`, `keys/`, `stage-reports/`, `locks/`
    /// and `tmp/`. Absent: the folder of this `config.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<PathBuf>,
    /// The session logs. Absent: `<state>/logs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<PathBuf>,
}

impl PathsConfig {
    /// Refuse a value that is not an absolute path, naming its key and
    /// `file`. The strict loader and [`PathsConfig::peek`] both ask here, so
    /// the two cannot disagree about what a valid table is.
    pub fn validate(&self, file: &Path) -> std::result::Result<(), LayoutRefusal> {
        for (key, value) in [("state", &self.state), ("logs", &self.logs)] {
            if let Some(value) = value.as_ref().filter(|v| !v.is_absolute()) {
                return Err(LayoutRefusal::RelativePath {
                    config_file: file.to_path_buf(),
                    key,
                    value: value.clone(),
                });
            }
        }
        Ok(())
    }

    /// `[paths]` alone from the config file at `file`, read leniently like
    /// `startup::peek_logging_config`: a stale key or a bad value in any
    /// OTHER table, which the strict loader refuses, does not stop the
    /// program from finding the archive, where `config check` can then name
    /// that fault. `Ok(None)` for a file that is not there and for one with
    /// no `[paths]` table: everything is beside the config.
    ///
    /// Unlike the other peeks this one can fail, because a wrong answer here
    /// is a different archive, not a different verbosity: a file that cannot
    /// be read, one that is not TOML at all, a `[paths]` that is not a table
    /// of the two keys, and a relative value are each a [`LayoutRefusal`]
    /// naming the file. The caller decides what an unreadable file means
    /// for it ([`crate::startup`]).
    pub fn peek(file: &Path) -> std::result::Result<Option<PathsConfig>, LayoutRefusal> {
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(LayoutRefusal::ConfigUnreadable {
                    config_file: file.to_path_buf(),
                    why: e.to_string(),
                })
            }
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| LayoutRefusal::ConfigNotToml {
            config_file: file.to_path_buf(),
            why: "it is not valid UTF-8".to_string(),
        })?;
        Self::peek_text(text, file)
    }

    /// [`PathsConfig::peek`] on text already in hand; `file` is named in the
    /// refusals and never read.
    pub fn peek_text(
        text: &str,
        file: &Path,
    ) -> std::result::Result<Option<PathsConfig>, LayoutRefusal> {
        let doc: toml::Table = text.parse().map_err(|e: toml::de::Error| {
            let line = e
                .span()
                .map(|span| text[..span.start.min(text.len())].matches('\n').count() + 1);
            LayoutRefusal::ConfigNotToml {
                config_file: file.to_path_buf(),
                why: match line {
                    Some(line) => format!("line {line}: {}", e.message()),
                    None => e.message().to_string(),
                },
            }
        })?;
        let Some(table) = doc.get("paths") else {
            return Ok(None);
        };
        let paths: PathsConfig = table.clone().try_into().map_err(|e: toml::de::Error| {
            LayoutRefusal::PathsMalformed {
                config_file: file.to_path_buf(),
                why: e.message().to_string(),
            }
        })?;
        paths.validate(file)?;
        Ok(Some(paths))
    }

    /// Whether the file at `file`, which is not TOML, may hold a `[paths]`
    /// table all the same: a line that begins with the word, as a header
    /// (whole or cut short), a dotted key or a key. Then the archive may be
    /// elsewhere; without one it is beside the file, as before 2.6.0. In
    /// doubt it may: a file that cannot be read again, or holds NUL bytes
    /// (UTF-16 text), says nothing either way.
    pub fn may_be_in(file: &Path) -> bool {
        let Ok(bytes) = std::fs::read(file) else {
            return true;
        };
        if bytes.contains(&0) {
            return true;
        }
        String::from_utf8_lossy(&bytes)
            .split(['\n', '\r'])
            .any(|line| {
                line.trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, '[' | '"' | '\'' | '\u{feff}')
                })
                .strip_prefix("paths")
                .is_some_and(|rest| {
                    !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                })
            })
    }
}

/// A refusal about where an archive's files are (2.6.0, ADR-0012 item 372):
/// what [`crate::error::TapectlError::Layout`] carries. Each names the file
/// or folder at fault and says what to do; none is a fall-through to another
/// archive (`docs/design/v2.6-install-plan.md` 3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutRefusal {
    /// The config file is there and this account cannot read it, so its
    /// `[paths]` is unknown.
    ConfigUnreadable { config_file: PathBuf, why: String },
    /// This host's system config was named and is not there: the package is
    /// installed and `setup --system` has not run, or the file is lost.
    SystemConfigMissing { system_config: PathBuf },
    /// The config file is not TOML at all, so its `[paths]` is unknown.
    ConfigNotToml { config_file: PathBuf, why: String },
    /// The file is TOML and its `[paths]` is not a table of `state` and
    /// `logs` (an unknown key, a value that is not a string).
    PathsMalformed { config_file: PathBuf, why: String },
    /// `[paths] <key>` is not an absolute path.
    RelativePath {
        config_file: PathBuf,
        key: &'static str,
        value: PathBuf,
    },
    /// `[paths] state` names a folder that is not there. Never created:
    /// an empty mount point would get a second archive.
    StateMissing {
        config_file: PathBuf,
        state: PathBuf,
    },
    /// `[paths] state` names something that is not a folder.
    StateNotAFolder {
        config_file: PathBuf,
        state: PathBuf,
    },
    /// This account has a `~/.tapectl` and the archive the system config
    /// places is its too (it owns the state folder, or the config where that
    /// folder cannot say): two archives answer for it.
    TwoArchives {
        own_home: PathBuf,
        system_config: PathBuf,
        state: PathBuf,
    },
    /// `--home` named one folder and the `[paths] state` of the file
    /// `--config` named placed the archive in another: two archives were
    /// named by one command (the plan's section 15).
    HomeAndConfigDisagree {
        home: PathBuf,
        config_file: PathBuf,
        state: PathBuf,
        /// `TAPECTL_HOME` named the home, not `--home`.
        by_env: bool,
    },
    /// Root, on a host with a system config, with no home named (ADR-0012
    /// items 62 and 213). `state` is the folder the config places, when it
    /// could be read.
    RootBesideSystemConfig {
        system_config: PathBuf,
        state: Option<PathBuf>,
    },
    /// Root, beside a system config, where `--home` or `TAPECTL_HOME` named
    /// one folder (`named`) and the config's `[paths] state` places the
    /// archive in another: the name is not the home acted on, so it is no
    /// leave to act there as root (ADR-0012 items 62 and 213).
    RootNamedAnotherHome {
        config_file: PathBuf,
        state: PathBuf,
        named: PathBuf,
    },
    /// Plain `tapectl setup` where the system config chose the archive: that
    /// one is the host's, and `setup --system` sets it up (the guarantees
    /// ledger's G18, `docs/design/v2.6-guarantees.md`).
    SetupOfSystemArchive {
        system_config: PathBuf,
        state: PathBuf,
    },
    /// The config writer could not make its new file in the config's
    /// folder (T1.4). Nothing was changed.
    ConfigFolderNotWritable {
        config_file: PathBuf,
        folder: PathBuf,
        why: String,
    },
}

impl std::fmt::Display for LayoutRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        /// What every "cannot tell where the archive is" refusal ends with.
        const UNKNOWN: &str = "so tapectl cannot tell where this archive is: a `[paths]` table \
             in that file may place the catalog and the keys somewhere else, and looking beside \
             the file would be a guess";
        match self {
            LayoutRefusal::ConfigUnreadable { config_file, why } => write!(
                f,
                "the config file {} cannot be read ({why}), {UNKNOWN}. Run the command as the \
                 account the archive belongs to (`tapectl-op <command>` runs it as the service \
                 user), or name an archive of your own with --home <dir>.",
                config_file.display()
            ),
            LayoutRefusal::SystemConfigMissing { system_config } => write!(
                f,
                "this host's system config {} is not there, {UNKNOWN}. If this host has not \
                 been set up, `tapectl setup --system` writes it. If it has, the file is lost: \
                 put it back from a copy, with the `[paths]` it had. For an archive of your \
                 own, name its folder: --home <dir>.",
                system_config.display()
            ),
            LayoutRefusal::ConfigNotToml { config_file, why } => write!(
                f,
                "the config file {} is not valid TOML ({why}), {UNKNOWN}. Fix the file \
                 (`tapectl config check` names each fault), then run this again.",
                config_file.display()
            ),
            LayoutRefusal::PathsMalformed { config_file, why } => write!(
                f,
                "{}: [paths] is not a table of `state` and `logs`, each an absolute path \
                 ({why}), {UNKNOWN}. Fix the table (`tapectl config check` names each fault), \
                 then run this again.",
                config_file.display()
            ),
            LayoutRefusal::RelativePath {
                config_file,
                key,
                value,
            } => write!(
                f,
                "{}: paths.{key} = {:?} is not an absolute path. [paths] is read for every \
                 account and from every working directory, so a relative path would name a \
                 different folder each time: write the whole path, from `/`.",
                config_file.display(),
                value.display().to_string()
            ),
            LayoutRefusal::StateMissing { config_file, state } => write!(
                f,
                "the state folder {} does not exist (`[paths] state` in {} names it): is its \
                 filesystem mounted? tapectl does not create it, because a catalog made in an \
                 empty mount point would be a second archive. Mount it, or correct `[paths] \
                 state`.",
                state.display(),
                config_file.display()
            ),
            LayoutRefusal::StateNotAFolder { config_file, state } => write!(
                f,
                "the state folder {} is not a folder (`[paths] state` in {} names it). It holds \
                 the catalog and the keys: correct `[paths] state`.",
                state.display(),
                config_file.display()
            ),
            LayoutRefusal::TwoArchives {
                own_home,
                system_config,
                state,
            } => write!(
                f,
                "two archives answer for this account: its own {}, and this host's, which the \
                 system config {} places in {}; this account owns both. tapectl will not \
                 choose between them. Name the one you mean, `tapectl --config {} <command>` \
                 for this host's or `tapectl --home {} <command>` for the other, and move the \
                 one that should not be there out of the way.",
                own_home.display(),
                system_config.display(),
                state.display(),
                crate::unit::shell_word(&system_config.display().to_string()),
                crate::unit::shell_word(&own_home.display().to_string())
            ),
            LayoutRefusal::HomeAndConfigDisagree {
                home,
                config_file,
                state,
                by_env,
            } => {
                // A set TAPECTL_HOME outranks --config, so leaving --home out
                // is not enough there.
                let (by, without) = if *by_env {
                    ("TAPECTL_HOME", "env -u TAPECTL_HOME ")
                } else {
                    ("--home", "")
                };
                write!(
                    f,
                    "this command names two archives: {by} names {}, and `[paths] state` in {}, \
                     the file --config names, is {}. Give one of them: `{without}tapectl \
                     --config {} <command>` works on the one in {}, `tapectl --home {} \
                     <command>` on the other.",
                    home.display(),
                    config_file.display(),
                    state.display(),
                    crate::unit::shell_word(&config_file.display().to_string()),
                    state.display(),
                    crate::unit::shell_word(&home.display().to_string())
                )
            }
            LayoutRefusal::RootBesideSystemConfig {
                system_config,
                state,
            } => write!(
                f,
                "refusing to run as root: the system config {} places this host's archive{}, \
                 which belongs to the service user, and as root tapectl would open \
                 /root/.tapectl instead. Run it as the service user: tapectl-op <command>, e.g. \
                 `tapectl-op status`. To act on a home as root on purpose, name it with --home \
                 <dir> or TAPECTL_HOME.",
                system_config.display(),
                state
                    .as_ref()
                    .map(|s| format!(" ({})", s.display()))
                    .unwrap_or_default()
            ),
            LayoutRefusal::RootNamedAnotherHome {
                config_file,
                state,
                named,
            } => write!(
                f,
                "refusing to run as root: {} was named as the home, but `[paths] state` in {} \
                 places the archive in {}, and root working there would leave files its owner \
                 cannot use. Run this host's archive as the service user: tapectl-op \
                 <command>. To act on that archive as root on purpose, name its own folder: \
                 `tapectl --home {} --config {} <command>`.",
                named.display(),
                config_file.display(),
                state.display(),
                crate::unit::shell_word(&state.display().to_string()),
                crate::unit::shell_word(&config_file.display().to_string())
            ),
            LayoutRefusal::SetupOfSystemArchive {
                system_config,
                state,
            } => write!(
                f,
                "`tapectl setup` refuses this archive, {}: it was named by the system config {}, \
                 so it is this host's own, set up and upgraded by `tapectl setup --system` and \
                 used through `tapectl-op <command>`. For an archive of your own, name its \
                 folder: `tapectl --home DIR setup`",
                state.display(),
                system_config.display()
            ),
            LayoutRefusal::ConfigFolderNotWritable {
                config_file,
                folder,
                why,
            } => write!(
                f,
                "cannot write {}: this account cannot make a file in its folder {} ({why}). \
                 tapectl writes a config by making a new file beside it and renaming that into \
                 place, so the account that runs tapectl must be able to write the folder. \
                 Nothing was changed.",
                config_file.display(),
                folder.display()
            ),
        }
    }
}

impl From<LayoutRefusal> for TapectlError {
    fn from(refusal: LayoutRefusal) -> Self {
        TapectlError::Layout(refusal)
    }
}

/// Root configuration — maps to ~/.tapectl/config.toml.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// `[paths]`: where the state folder and the session logs are, for a
    /// config that does not have them beside it (2.6.0). `None`, the table
    /// absent, is the single folder every config before 2.6.0 describes; it
    /// is not serialized, so `init`'s config has no such table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<PathsConfig>,

    /// GNU tar, the writer of Layout 3's data zone (`volume-format-v3.md`
    /// §3.1; D11). A `[dar]` table is an unknown key, refused by name
    /// (ADR-0012 item 258(d)).
    #[serde(default)]
    pub tar: TarConfig,

    #[serde(default)]
    pub backends: BackendsConfig,

    // Skipped when empty for the same reason as `BackendsConfig::lto` (issue
    // #345): an inline `archive_sets = []` makes a later `[[archive_sets]]`
    // table a duplicate key, so the operator's documented move — append a
    // table to the file `init` wrote — broke every command. An absent key
    // deserializes to the same empty Vec.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive_sets: Vec<ArchiveSetConfig>,

    #[serde(default)]
    pub defaults: DefaultsConfig,

    #[serde(default)]
    pub staging: StagingConfig,

    #[serde(default)]
    pub discovery: DiscoveryConfig,

    /// Skipped when empty — see `archive_sets` above (issue #345).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collections: Vec<CollectionConfig>,

    #[serde(default)]
    pub compaction: CompactionConfig,

    #[serde(default)]
    pub logging: LoggingConfig,

    /// The quiet-host check (ADR-0012, 2026-09-24 amendment, item 7): what
    /// `tapectl host check` and `volume write`'s pre-flight look for.
    /// `None` when the file has no `[host_check]` table — every key then
    /// takes its default, via [`Config::host_check`]. An `Option` rather
    /// than a defaulted struct only so a fresh `init` config does not
    /// serialize the defaults as a live table: `init` appends
    /// [`HOST_CHECK_EXAMPLE`], commented out, instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_check: Option<HostCheckConfig>,

    /// `[health]` — what `audit` and `report health` flag in the drive's
    /// health readings (issue #421). `None` when the file has no `[health]`
    /// table; every key then takes its default, via [`Config::health`].
    /// An `Option` for the reason `host_check` is one: a fresh `init` config
    /// does not serialize the defaults as a live table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthConfig>,

    /// `[ops]` — operator visibility without sudo (issue #393). `None` (no
    /// table) keeps the home private to the user tapectl runs as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ops: Option<OpsConfig>,

    /// The file this config was read from, when it was read from one
    /// ([`Config::load`], [`Config::from_text`]): what an error that sends
    /// the operator to the file names (ADR-0012 item 214: the missing-drive
    /// error names the real config path). Never in the file: `serde(skip)`,
    /// so neither read nor written.
    #[serde(skip)]
    pub source_file: Option<PathBuf>,

    /// Whether `[staging] directory` is the default because the file does
    /// not write it, so that [`Config::settle_on`] may place it. `serde(skip)`.
    #[serde(skip)]
    pub staging_defaulted: bool,

    /// Whether the archive's layout is split, as the paths this command
    /// resolved say ([`Config::settle_on`]); `None` until then. `serde(skip)`.
    #[serde(skip)]
    pub settled_split: Option<bool>,
}

/// `[health]` (issue #421, ADR-0012 2026-10-06 item 12). Advisory: a finding
/// is an `audit` warning, never a refusal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthConfig {
    /// Flag a cartridge whose newest verify corrected more read errors per
    /// GiB than this many times its previous verify's. PROVISIONAL: the
    /// default, 2.0, is a starting point to be set from home2's recorded
    /// verifies (ADR-0012: no thresholds invented ahead of the data). At
    /// least 1.0.
    #[serde(default = "default_read_error_rise_factor")]
    pub read_error_rise_factor: f64,
}

fn default_read_error_rise_factor() -> f64 {
    crate::tape::read_errors::DEFAULT_RISE_FACTOR
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            read_error_rise_factor: default_read_error_rise_factor(),
        }
    }
}

/// `[ops]`: a group whose members may read the session logs — and nothing
/// else in the home — so an operator's own account can run `tapectl status`
/// against the service user's home without sudo (issue #393).
///
/// With `group` set, every command run as the service user keeps the home
/// at 0710 and `logs/` at 2750 (setgid, so each new log takes the group),
/// owned by that group, and writes session logs 0640; every other entry
/// of the home (`config.toml`, the catalog, the keys, `locks/`, `tmp/`, …)
/// loses its group and other bits, because traversing the home would
/// otherwise reach any of them by name
/// (`TapectlPaths::ensure_dirs_shared`) — a member can name them and open
/// none.
/// The service user must itself be a member, so it can give the
/// directories the group (`chgrp` is limited to one's own groups);
/// `config check` says when anything here is not as it should be.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpsConfig {
    /// The group, by name (e.g. `tapectl-ops`).
    pub group: String,
}

/// `[host_check]` — what counts as a noisy host before a tape write
/// (ADR-0012, 2026-09-24 amendment, item 7; `docs/operator-guide.md`, "A
/// quiet host while the tape runs"). Every key is optional. A finding is a
/// warning that asks for confirmation — never a refusal — so these are
/// thresholds for "ask the operator", not limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCheckConfig {
    /// systemd units that compete with a write while they are active
    /// (a timer is active while it is armed). Host-specific, so empty by
    /// default; e.g. `["homorg-db-suite.timer", "homorg-prune-target.timer"]`.
    #[serde(default)]
    pub contender_units: Vec<String>,
    /// Process names (`/proc/<pid>/comm`, which the kernel truncates to 15
    /// characters) that compete with a write while they run.
    #[serde(default = "default_contender_processes")]
    pub contender_processes: Vec<String>,
    /// The 1-minute load average divided by the CPU count, above which the
    /// host is loaded.
    #[serde(default = "default_max_load_per_cpu")]
    pub max_load_per_cpu: f64,
    /// `MemAvailable` below this many MiB is short of memory. 0 turns the
    /// memory check off.
    #[serde(default = "default_min_available_mb")]
    pub min_available_mb: u64,
    /// `/proc/pressure/memory`'s `full avg60` (percent of the last minute
    /// in which every task was stalled on memory) above which memory is
    /// under pressure.
    #[serde(default = "default_max_pressure_pct")]
    pub max_memory_pressure_pct: f64,
    /// `/proc/pressure/io`'s `full avg60`, likewise for I/O.
    #[serde(default = "default_max_pressure_pct")]
    pub max_io_pressure_pct: f64,
}

/// Builds and CI jobs, by the name each runs under WHILE it works — not the
/// daemons that idle beside them all day (`dockerd`, `buildkitd`,
/// `containerd-shim`, the Actions runner's `Runner.Listener`), which would
/// make every check on a normal host a finding. `docker` is the CLI, present
/// only while someone is building or pulling; `Runner.Worker` is the process
/// a GitHub Actions runner starts for a job and exits after it.
pub const DEFAULT_CONTENDER_PROCESSES: &[&str] = &["cargo", "rustc", "docker", "Runner.Worker"];

fn default_contender_processes() -> Vec<String> {
    DEFAULT_CONTENDER_PROCESSES
        .iter()
        .map(|s| s.to_string())
        .collect()
}
/// 1.0: the CPUs are saturated. Anything lighter is left to the contender
/// list and the pressure figures, which measure stalls directly rather than
/// inferring them from a queue length.
fn default_max_load_per_cpu() -> f64 {
    1.0
}
/// "Keep a few GB free" (the operator guide): a process killed for memory
/// pressure mid-write costs the cartridge its session.
fn default_min_available_mb() -> u64 {
    2048
}
/// 10% of the last minute fully stalled. `full avg60`, not `some avg10`: a
/// ten-second window swings with every burst of a neighbour's build, and
/// the check asks a question the operator must answer, so it should not
/// flicker.
fn default_max_pressure_pct() -> f64 {
    10.0
}

impl Default for HostCheckConfig {
    fn default() -> Self {
        Self {
            contender_units: Vec::new(),
            contender_processes: default_contender_processes(),
            max_load_per_cpu: default_max_load_per_cpu(),
            min_available_mb: default_min_available_mb(),
            max_memory_pressure_pct: default_max_pressure_pct(),
            max_io_pressure_pct: default_max_pressure_pct(),
        }
    }
}

/// The `[host_check]` table as `init` documents it: commented out, every
/// key at its default. Appended after serialization for the same reason as
/// [`LTO_BACKEND_EXAMPLE`] — TOML round-trips drop comments.
pub const HOST_CHECK_EXAMPLE: &str = r#"
# ---------------------------------------------------------------------------
# Quiet-host check. `tapectl host check` and `volume write`'s pre-flight warn
# (and ask) when these trip; they never refuse. The values shown are the
# defaults. List this host's own contenders -- e.g. a CI runner's timers --
# in contender_units, so `volume write` checks them too.
# ---------------------------------------------------------------------------
# [host_check]
# contender_units = []            # e.g. ["homorg-db-suite.timer", "homorg-prune-target.timer"]
# contender_processes = ["cargo", "rustc", "docker", "Runner.Worker"]
# max_load_per_cpu = 1.0          # 1-minute load average / CPU count
# min_available_mb = 2048         # MemAvailable floor, MiB (0 = off)
# max_memory_pressure_pct = 10.0  # /proc/pressure/memory full avg60
# max_io_pressure_pct = 10.0      # /proc/pressure/io full avg60
"#;

/// `[tar]`: the one key `binary` (D11), a bare name found on `PATH`, or a
/// path. The floor it is held to is GNU tar 1.35 built with ACL support
/// (ADR-0012 item 274; `tar::probe`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TarConfig {
    #[serde(default = "default_tar_binary")]
    pub binary: String,
}

/// Bare `tar`, found on `PATH` when run: never a hard-coded `/usr/bin/tar`,
/// since a host whose system tar is below the floor has the writer's tar in
/// `/usr/local` (ADR-0012 item 275).
fn default_tar_binary() -> String {
    "tar".to_string()
}

impl Default for TarConfig {
    fn default() -> Self {
        Self {
            binary: default_tar_binary(),
        }
    }
}

/// `device_sg` as written in the file: a string, never an empty one. Absence
/// (the `default`) is the supported way to ask for the derived node
/// (issue #431); an explicit `""` would be indistinguishable from it after
/// the parse, so it is refused here, by name, with the fix.
fn de_device_sg<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let s = String::deserialize(deserializer)?;
    if s.trim().is_empty() {
        return Err(D::Error::custom(
            "device_sg is empty — remove the line and tapectl derives the node from \
             device_tape, or set it to the drive's /dev/sgN",
        ));
    }
    Ok(s)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendsConfig {
    // Skipped when empty so a fresh `init` does not write a bare `lto = []`.
    // That stub is not harmless: TOML rejects a later `[[backends.lto]]` table
    // as a duplicate key, so `drive add` (#126) could not append to the very
    // file `init` had just written. Deserialization is unaffected — the
    // `default` covers an absent key, which is what "no drives yet" means.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lto: Vec<LtoBackendConfig>,
}

/// A configured LTO drive.
///
/// ADR-0010: a drive declares only what it can natively write
/// (`generation`) — the medium's actual generation is a fact about the
/// cartridge, detected at `volume init` (`tape::media_detect`), never
/// declared here. `media_type`/`nominal_capacity` (the pre-ADR-0010 fields)
/// and `block_size`/`hardware_compression` (deleted as inert, spec W4) are
/// rejected by name via `#[serde(deny_unknown_fields)]` — see
/// [`Config::load`]'s stale-field pre-scan for the friendly error a stale
/// config gets instead of a raw serde message. `capacity_override` survives
/// as the sole legitimate way to lie about capacity, for virtual drives
/// (mhvtl) and the microcosm test harnesses only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LtoBackendConfig {
    pub name: String,
    pub device_tape: String,
    /// The SCSI generic node of the SAME drive, read for its cartridge chip
    /// (MAM) and health log pages. **Optional in the file** (issue #431: one
    /// device path per drive): when the key is absent,
    /// [`Config::fill_derived_sg_nodes`] fills it at load from the node the
    /// kernel binds to `device_tape`
    /// ([`crate::tape::drive_identity::sg_node_for_tape`], sysfs only), so a
    /// `/dev/sgN` renumbering stops mattering. A configured value is an
    /// override: it is kept as written, and a write still refuses one the
    /// kernel proves is another drive's (#329).
    ///
    /// **Three states after a load, one invariant.** Configured; derived; or
    /// EMPTY — absent and not derivable (a drive that is not attached, a
    /// non-st path). Empty is never used: every reader reaches its backend
    /// through [`resolve_lto_backend`] / [`resolve_device`] (or
    /// `tape::contact_runner::sweep::health_backend`), and each refuses or drops an empty
    /// one by name through
    /// [`crate::tape::drive_identity::sg_pairing_problem`]. An explicit
    /// `device_sg = ""` is a load error, so the empty state cannot be
    /// written on purpose. The derived value is never written back to the
    /// file (`Config::save` is `init`'s alone; every edit goes through
    /// `config_edit`).
    #[serde(
        default,
        deserialize_with = "de_device_sg",
        skip_serializing_if = "String::is_empty"
    )]
    pub device_sg: String,
    /// The generation this drive natively writes, e.g. `"LTO-6"`. Checked via
    /// [`validate_drive_generation`] — `config check` (and every
    /// `Config::load`, via `validate_sizes`) errors if it does not parse, or
    /// names a real medium format no drive IS (`"LTO-7-M8"`, issue #186).
    pub generation: String,
    /// Capacity override for a DRIVE that lies about its media — virtual
    /// drives (mhvtl) and the microcosm harnesses, and nothing else.
    ///
    /// It is drive-wide, so it applies to every cartridge this drive ever
    /// touches. A cartridge whose real capacity differs from its generation's
    /// marketed figure is a fact about that CARTRIDGE and belongs on the
    /// cartridge row via `cartridge register --capacity` (ADR-0010: capacity
    /// is a function of generation, overridden by the drive's
    /// `capacity_override`, then by the bound cartridge's `nominal_capacity`).
    /// Reaching for this knob to describe one tape silently mis-sizes all of
    /// them.
    ///
    /// Checked ahead of the bound cartridge row and the generation table in
    /// every capacity resolution (ADR-0010); `config check` warns when this is
    /// set, since a real drive should never need it.
    ///
    /// Decimal, as printed on the cartridge (`K`=10^3 ... `T`=10^12;
    /// ADR-0012), parsed by [`crate::media::parse_capacity_to_bytes`] — not
    /// the binary unit `enospc_buffer` uses.
    ///
    /// **All three readers agree** (closed by issue #200, verified by
    /// `volume_init_parses_capacity_override_decimally`):
    /// [`LtoBackendConfig::planning_capacity_bytes`], `Config::validate_sizes`
    /// and `volume::write::volume_init` — the last being the one that actually
    /// decides and stores `volumes.capacity_bytes` under ADR-0010 decision 3.
    ///
    /// This comment described the opposite until 2026-09-17 (issue #216): it
    /// still carried #168's "known gap", where init parsed this field with the
    /// binary `staging::parse_size_to_bytes` and the same string meant two
    /// different byte counts. #200 fixed that and this text was not updated —
    /// worth noting because a stale "known gap" reads as a live warning and
    /// invites someone to re-fix what is already fixed.
    #[serde(default)]
    pub capacity_override: Option<String>,
    /// The **fill ceiling** (issue #391, ADR-0012 2026-10-06 items 9 and 16):
    /// the fraction of a volume's capacity a write may fill. Every write's
    /// pre-flight capacity gate refuses a layout above it, and `volume plan`,
    /// `collection plan` and `collection run` size batches with it. A value
    /// in (0, 1]; `--fill-ceiling` overrides it for one command
    /// ([`Config::with_fill_ceiling`]).
    ///
    /// It replaces `usable_capacity_factor` (default 0.92), which already
    /// was this knob under another name; the old key is refused by name
    /// ([`stale_backend_fields_message`]). The default is the CTO's ruling,
    /// 97%, to be tuned from the capacity each write records using
    /// (`write_capacity_used` events, [`crate::tape::feed_ratio`]).
    #[serde(default = "default_fill_ceiling")]
    pub fill_ceiling: f64,
    #[serde(default = "default_enospc_buffer")]
    pub enospc_buffer: String,
    /// The **post-warning room** (issue #479, ADR-0012 2026-10-17 item 100):
    /// how much a write can still put on a cartridge between this drive's
    /// early warning and the hard end of the medium, as MEASURED by
    /// `scripts/lto-profile.sh` (the lower of the walk it makes to the hard
    /// end and the drive's own figure, log page 0x0c "minimum native
    /// capacity from EW to EOP"). Optional: absent means nobody measured it
    /// and nothing is checked.
    ///
    /// When set, a slice plus the seal must fit in HALF of the smallest such
    /// room among the configured drives (a 2x margin for wear and variance):
    /// `config check` reports (as an error, exiting non-zero) a `slice_size` in
    /// `[defaults]` or an `[[archive_sets]]` entry that does not, `config set`
    /// refuses an edit that makes one, and `stage create` refuses the slice
    /// size in force for a unit ([`Config::slice_cap_problems`],
    /// [`Config::slice_cap_problem`]). The file still LOADS: nothing else
    /// reads `slice_size` or this key, and a staging setting must never block
    /// a restore.
    ///
    /// Decimal, like `capacity_override` and for the same reason: it is a
    /// physical amount of tape, and log page 0x0c states it in decimal MB
    /// (`K`=10^3 ... `T`=10^12; [`crate::media::parse_capacity_to_bytes`]).
    /// Above zero. It describes the DRIVE (its early-warning point and the
    /// medium it writes), so it is a drive-level key like `fill_ceiling`;
    /// capacity itself stays a property of the cartridge (ADR-0010).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_warning_bytes: Option<String>,
}

/// ADR-0012, 2026-10-06 amendment, item 16: 97% of the cartridge's capacity.
pub const DEFAULT_FILL_CEILING: f64 = 0.97;

fn default_fill_ceiling() -> f64 {
    DEFAULT_FILL_CEILING
}

/// Parse a fill ceiling as written on a command line: a fraction (`0.97`)
/// or a percentage (`97%`). Refuses anything outside (0, 1] — a ceiling
/// above the capacity is the end-of-tape abort this exists to prevent, and
/// zero would refuse every write.
pub fn parse_fill_ceiling(s: &str) -> std::result::Result<f64, String> {
    let t = s.trim();
    let value = match t.strip_suffix('%') {
        Some(pct) => pct
            .trim()
            .parse::<f64>()
            .map(|p| p / 100.0)
            .map_err(|_| format!("{s:?} is not a percentage"))?,
        None => t.parse::<f64>().map_err(|_| {
            format!("{s:?} is not a fraction such as 0.97 or a percentage such as 97%")
        })?,
    };
    validate_fill_ceiling(value)?;
    Ok(value)
}

/// The one range check every fill ceiling passes, config or flag.
pub fn validate_fill_ceiling(value: f64) -> std::result::Result<(), String> {
    if value.is_finite() && value > 0.0 && value <= 1.0 {
        Ok(())
    } else {
        Err(format!(
            "fill ceiling {value} is out of range: it is a fraction of the cartridge's \
             capacity, above 0 and at most 1 (e.g. 0.97 or 97%)"
        ))
    }
}
fn default_enospc_buffer() -> String {
    "50M".to_string()
}

/// What the seal takes of the post-warning room (issue #479, ADR-0012
/// 2026-10-17 item 100): the seal marker with its full copy of the front
/// index, padded to whole tape blocks, and the filemark after it.
///
/// The seal's size depends on the layout, which no config check or stage
/// create has: the marker is a short header plus one `[[files]]` entry per
/// tape file, about 170 bytes each (`position`, `type`, `size_bytes` and a
/// 64-character `sha256_encrypted`), so it grows with the number of files on
/// the tape. 16 MiB holds about 98,000 entries, which is a 30 TB LTO-10
/// cartridge written in 300 MB slices; the test
/// `the_seal_allowance_covers_the_seal_of_a_thirty_terabyte_tape` pins that
/// against the real generator. The 2x margin on the room covers the rest.
pub const SEAL_ALLOWANCE_BYTES: u64 = 16 * 1024 * 1024;

/// The tape's block, which every file is padded to ([`crate::store`]).
const TAPE_BLOCK_BYTES: u64 = 512 * 1024;
/// age's STREAM format: 64 KiB of plaintext per chunk, plus a 16-byte tag.
const AGE_CHUNK_BYTES: u64 = 64 * 1024;
const AGE_TAG_BYTES: u64 = 16;
/// The age header and its 16-byte payload nonce, at their largest
/// (ADR-0012 item 336, step 2b): [`crate::crypto::MAX_AGE_HEADER_BYTES`],
/// 64 KiB. A post-quantum header is the version line and the MAC line (70
/// bytes), one 1,557-byte `mlkem768x25519` stanza per recipient (tenant
/// keys, operator, escrow), and a grease stanza of up to 190 bytes, all
/// measured or read from age-core in step 2b (`crypto::recipient`). Every
/// write refuses more than `crypto::recipient::MAX_RECIPIENTS` (41)
/// recipients, so no header and nonce exceed this, and the cap's judgment
/// never underestimates a slice. (It was 4 KiB, room for two post-quantum
/// recipients, which a home's usual five outgrew.)
const AGE_HEADER_ALLOWANCE_BYTES: u64 = crate::crypto::MAX_AGE_HEADER_BYTES;

/// What one slice of `slice_size` bytes takes on the tape once age has
/// encrypted it and the writer has padded it to whole blocks.
pub fn slice_bytes_on_tape(slice_size: u64) -> u64 {
    let chunks = slice_size.div_ceil(AGE_CHUNK_BYTES);
    let cipher = slice_size + chunks * AGE_TAG_BYTES + AGE_HEADER_ALLOWANCE_BYTES;
    cipher.div_ceil(TAPE_BLOCK_BYTES) * TAPE_BLOCK_BYTES
}

/// The largest `slice_size` whose slice plus the seal ([`SEAL_ALLOWANCE_BYTES`])
/// fits in `budget` bytes of tape; `None` when not even the seal fits.
#[cfg(test)]
pub fn max_slice_size_within(budget: u64) -> Option<u64> {
    if budget < slice_bytes_on_tape(1) + SEAL_ALLOWANCE_BYTES {
        return None;
    }
    let (mut lo, mut hi) = (1u64, budget);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if slice_bytes_on_tape(mid) + SEAL_ALLOWANCE_BYTES <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// What the cap judges for a `slice_size` of `slice_size` bytes: the slice
/// itself, or for a packed staging its packed bound (`slice_size` plus the
/// algorithm's stated worst growth, `volume-format-v3.md` §3.4).
fn cap_bytes_for(slice_size: u64, packed: bool) -> u64 {
    if packed {
        crate::staging::packed_bound(slice_size)
    } else {
        slice_size
    }
}

/// Whether the cap accepts a `slice_size` of `slice_size` bytes inside `budget`
/// bytes of tape (a slice plus the seal).
fn slice_size_fits(slice_size: u64, packed: bool, budget: u64) -> bool {
    slice_bytes_on_tape(cap_bytes_for(slice_size, packed)) + SEAL_ALLOWANCE_BYTES <= budget
}

/// The largest `slice_size` an operator can SET that the cap accepts inside
/// `budget` bytes of tape (#588): a positive multiple of 512 (#562), judged
/// as the cap judges it (for a packed staging through the packed bound, so
/// the figure is the `slice_size`, never the bound). `None` when not even 512
/// bytes fit.
pub fn max_settable_slice_size_within(budget: u64, packed: bool) -> Option<u64> {
    if !slice_size_fits(512, packed, budget) {
        return None;
    }
    // The cap is monotone in the size, so the largest multiple of 512 is a
    // search over the count of 512-byte units.
    let (mut lo, mut hi) = (1u64, budget / 512 + 1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if slice_size_fits(mid * 512, packed, budget) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo * 512)
}

/// The smallest configured post-warning room, and the drive it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostWarningRoom {
    pub backend: String,
    /// The key as written (`"40G"`).
    pub text: String,
    pub bytes: u64,
}

impl LtoBackendConfig {
    /// The most a write may put on a volume of `capacity_bytes`: the
    /// capacity times [`LtoBackendConfig::fill_ceiling`] (issue #391). The
    /// one place that multiplication is written, for every gate and planner.
    pub fn fill_budget_bytes(&self, capacity_bytes: u64) -> u64 {
        (capacity_bytes as f64 * self.fill_ceiling) as u64
    }

    /// The measured post-warning room in bytes ([`Self::post_warning_bytes`]),
    /// `None` when the key is absent.
    pub fn post_warning_room_bytes(&self) -> Result<Option<u64>> {
        match &self.post_warning_bytes {
            None => Ok(None),
            Some(text) => {
                let bytes = crate::media::parse_capacity_to_bytes(text)?;
                if bytes <= 0 {
                    return Err(TapectlError::Config(format!(
                        "{text:?} is not above zero (omit the key when the room is not measured)"
                    )));
                }
                Ok(Some(bytes as u64))
            }
        }
    }

    /// The **plan bound** for a volume of `capacity_bytes` (ADR-0012 item 113;
    /// `volume-format-v3.md` §5.2, the closing paragraph): how far a plan may
    /// reach past the fill ceiling. `Some(capacity_bytes)` — 100% of the
    /// cartridge's nominal capacity, the figure decided at `volume init`
    /// (ADR-0010), never a figure of this drive's — when this drive declares
    /// [`Self::post_warning_bytes`]; `None` when it does not, and every plan
    /// then stops at the fill ceiling as before 1.6.0.
    ///
    /// The key is the condition and not the measure: what bounds the plan is
    /// the cartridge. A drive whose post-warning room has been measured can be
    /// trusted to seal short at its early warning, because the slice cap
    /// ([`Config::slice_cap_problem`], item 100) keeps a slice and the seal
    /// inside half of that room. The writing drive's own key decides, not the
    /// smallest across the drives (which is the slice cap's question).
    pub fn plan_bound_bytes(&self, capacity_bytes: u64) -> Result<Option<u64>> {
        Ok(self.post_warning_room_bytes()?.map(|_| capacity_bytes))
    }

    /// This drive's own native generation, parsed.
    pub fn native_generation(&self) -> Result<crate::media::Generation> {
        crate::media::Generation::parse(&self.generation).ok_or_else(|| {
            TapectlError::Config(format!(
                "backends.lto[\"{}\"].generation = {:?} is not a recognised LTO generation",
                self.name, self.generation
            ))
        })
    }

    /// Capacity for PLANNING a tape that is not loaded — `volume plan` and
    /// `collection plan`, which size batches before any cartridge is in the
    /// drive (ADR-0010, "Consequences").
    ///
    /// **No write path may call this.** ADR-0010 decision 3: capacity is
    /// decided once at `volume init`, from the generation of the medium
    /// ACTUALLY LOADED, and stored on `volumes.capacity_bytes`; every later
    /// gate (`write`, `resume`, `verify`) reads that row and config is never
    /// consulted for capacity again. Reading a drive's figure after init is
    /// exactly how issue #141 planned an LTO-5 cartridge as 2.5 TB. The name
    /// says so, which is why the `capacity_bytes()` alias that did not is
    /// gone (spec W4) rather than kept as a shorter way to say it.
    ///
    /// `media` is the operator's `--generation <GEN>`, defaulting to this drive's
    /// native generation. The cartridge row is deliberately absent from the
    /// precedence that [`crate::media::resolve_capacity`] applies here:
    /// nothing is bound yet, because nothing has been initialised. Once a
    /// volume exists, its own `volumes.capacity_bytes` is the authoritative
    /// figure and config is never consulted again.
    ///
    /// `capacity_override` is parsed decimally
    /// ([`crate::media::parse_capacity_to_bytes`], ADR-0012, issue #168), to
    /// agree with [`crate::media::Generation::native_capacity_bytes`] — the
    /// other input to the same [`crate::media::resolve_capacity`] call.
    pub fn planning_capacity_bytes(&self, media: Option<&str>) -> Result<u64> {
        let generation = match media {
            Some(m) => crate::media::Generation::parse(m).ok_or_else(|| {
                TapectlError::Other(format!(
                    "--generation {m:?} is not a recognised LTO generation \
                     (e.g. LTO-6, LTO-7, LTO-7-M8, LTO-8)"
                ))
            })?,
            None => self.native_generation()?,
        };
        let override_bytes = match &self.capacity_override {
            Some(cap) => Some(crate::media::parse_capacity_to_bytes(cap)? as u64),
            None => None,
        };
        Ok(crate::media::resolve_capacity(override_bytes, None, generation).0)
    }

    /// What one tape of `media` (default: this drive's own generation) can
    /// take, for PLANNING: its capacity times the fill ceiling, less the
    /// end-of-tape reserve — the per-tape budget `collection plan` packs
    /// against, and the most a single unit may be (issue #395, ADR-0012
    /// 2026-10-06 item 17: a unit is never split across cartridges). Same
    /// "no write path" rule as [`Self::planning_capacity_bytes`].
    ///
    /// It carries this drive's plan bound for the capacity planned
    /// ([`Self::plan_bound_bytes`], ADR-0012 item 113): `collection plan`
    /// packs batches to it when it is set ([`TapeBudget::packing_bytes`]).
    /// `bytes` and [`TapeBudget::describe`] stay the fill ceiling's, so every
    /// caller that reads only them is unchanged.
    pub fn planning_tape_budget(&self, media: Option<&str>) -> Result<TapeBudget> {
        let capacity_bytes = self.planning_capacity_bytes(media)?;
        let generation = match media {
            Some(m) => crate::media::Generation::parse(m)
                .map(|g| g.to_string())
                .unwrap_or_else(|| m.to_string()),
            None => self.native_generation()?.to_string(),
        };
        Ok(TapeBudget::new(
            format!("one {generation} tape"),
            capacity_bytes,
            self.fill_ceiling,
            crate::staging::parse_size_to_bytes(&self.enospc_buffer)?.max(0) as u64,
            self.capacity_override.is_some(),
        )
        .with_plan_bound(self.plan_bound_bytes(capacity_bytes)?))
    }
}

/// One tape's planning budget, and how it was reached (issues #391, #395):
/// the figures a refusal names so the operator can see which one binds.
#[derive(Debug, Clone, PartialEq)]
pub struct TapeBudget {
    /// What the budget is for, as a message names it: `one LTO-6 tape`
    /// (planning by generation) or `volume "L6-0001"` (a destination).
    pub subject: String,
    /// The capacity planned against (the generation table's, or a virtual
    /// drive's `capacity_override`).
    pub capacity_bytes: u64,
    /// The fill ceiling applied.
    pub fill_ceiling: f64,
    /// The end-of-tape reserve (`enospc_buffer`) subtracted.
    pub reserve_bytes: u64,
    /// `capacity_bytes * fill_ceiling - reserve_bytes`: what one tape takes
    /// under the fill ceiling, and the most a single unit may be.
    pub bytes: u64,
    /// The capacity is the drive's `capacity_override`, not the table's.
    pub overridden: bool,
    /// The plan bound (ADR-0012 item 113,
    /// [`LtoBackendConfig::plan_bound_bytes`]): `capacity_bytes` when the
    /// drive declares `post_warning_bytes`, so a batch may reach past the
    /// fill ceiling to the whole nominal capacity; `None` stops it at
    /// [`Self::bytes`].
    pub plan_bound_bytes: Option<u64>,
}

impl TapeBudget {
    pub fn new(
        subject: String,
        capacity_bytes: u64,
        fill_ceiling: f64,
        reserve_bytes: u64,
        overridden: bool,
    ) -> Self {
        let bytes = ((capacity_bytes as f64 * fill_ceiling) as u64).saturating_sub(reserve_bytes);
        TapeBudget {
            subject,
            capacity_bytes,
            fill_ceiling,
            reserve_bytes,
            bytes,
            overridden,
            plan_bound_bytes: None,
        }
    }

    /// The budget with a plan bound (ADR-0012 item 113); `None` leaves it at
    /// the fill ceiling.
    pub fn with_plan_bound(mut self, plan_bound_bytes: Option<u64>) -> Self {
        self.plan_bound_bytes = plan_bound_bytes;
        self
    }

    /// What one batch is packed against: the plan bound when there is one,
    /// with no end-of-tape reserve under it (the reserve is the fill
    /// ceiling's; past it the short seal is the defence), and [`Self::bytes`]
    /// otherwise.
    pub fn packing_bytes(&self) -> u64 {
        self.plan_bound_bytes.unwrap_or(self.bytes)
    }

    /// [`Self::describe`], and the plan bound when there is one: what a batch
    /// is packed against, for `collection plan` to say why a batch is larger
    /// than the fill ceiling.
    pub fn describe_packing(&self) -> String {
        match self.plan_bound_bytes {
            None => self.describe(),
            Some(bound) => format!(
                "{}; a batch may reach past the fill ceiling to {} ({bound} bytes), the whole \
                 nominal capacity, because the drive declares post_warning_bytes: the unit \
                 that carries a batch past that continues on the next cartridge, where the \
                 tape's early warning ends it (ADR-0012 items 113, 288 and 289)",
                self.describe(),
                crate::util::format_bytes_decimal(i64::try_from(bound).unwrap_or(i64::MAX)),
            ),
        }
    }

    /// `"one LTO-6 tape takes 2.42 TB (2424947571200 bytes): its 2.50 TB
    /// capacity at the 97% fill ceiling, less the 50.0 MiB end-of-tape
    /// reserve"` — the limit, and each figure it comes from.
    pub fn describe(&self) -> String {
        let dec = |b: u64| crate::util::format_bytes_decimal(i64::try_from(b).unwrap_or(i64::MAX));
        format!(
            "{} takes {} ({} bytes): its {} capacity{} at the {}% fill ceiling, less the {} \
             end-of-tape reserve",
            self.subject,
            dec(self.bytes),
            self.bytes,
            dec(self.capacity_bytes),
            if self.overridden {
                " (the drive's capacity_override)"
            } else {
                ""
            },
            crate::volume::layout_model::fill_ceiling_percent(self.fill_ceiling),
            crate::util::format_bytes_binary(i64::try_from(self.reserve_bytes).unwrap_or(i64::MAX)),
        )
    }
}

/// One `[[archive_sets]]` table. Every key but `name` is optional; `archive-set
/// sync` writes exactly the keys a table names and leaves the others as they
/// are in the database (issue #346). The keys mean what their `[defaults]`
/// namesakes mean (see [`DefaultsConfig`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSetConfig {
    pub name: String,
    pub min_copies: Option<i32>,
    pub required_locations: Option<Vec<String>>,
    pub encrypt: Option<bool>,
    pub compression: Option<String>,
    /// Item 287: the level this set's `compression` packs at. Absent means
    /// the set does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression_level: Option<i64>,
    pub checksum_mode: Option<String>,
    pub verify_interval_days: Option<i32>,
    pub slice_size: Option<String>,
    pub preserve_xattrs: Option<bool>,
    pub preserve_acls: Option<bool>,
    pub dirty_on_metadata_change: Option<bool>,
    /// #493 (ADR-0012 items 149, 155, 156): how many copies this set's units
    /// should hold at each named location, `copies_at = { home = 1, offsite
    /// = 1 }`. Absent means the set does not say; `sync` writes the catalog
    /// column only when the table names it, and refuses a name that is not
    /// a registered location, as it does `required_locations`'. Last in the
    /// struct, so a serialized table puts it after the plain keys.
    pub copies_at: Option<BTreeMap<String, i64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultsConfig {
    #[serde(default = "default_slice_size")]
    pub slice_size: String,
    #[serde(default = "default_compression")]
    pub compression: String,
    /// The level `compression` packs each slice at (item 287; D15): within
    /// the algorithm's own range (gzip 1-9, xz 0-9, zstd 1-19). Absent: the
    /// algorithm's default (gzip 6, xz 6, zstd 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression_level: Option<i64>,
    #[serde(default = "default_checksum_mode")]
    pub checksum_mode: String,
    #[serde(default = "default_true")]
    pub encrypt: bool,
    /// Archive extended attributes: gives tar `--xattrs` (D11).
    #[serde(default = "default_true")]
    pub preserve_xattrs: bool,
    /// Archive POSIX ACLs: gives tar `--acls` (D11).
    #[serde(default = "default_true")]
    pub preserve_acls: bool,
    /// Resolved by the policy chain but read by nothing yet: dirty
    /// detection compares path, size and mtime only. `config check` notes
    /// `true` (`policy::decorative`, issue #347).
    #[serde(default)]
    pub dirty_on_metadata_change: bool,
    #[serde(default)]
    pub global_excludes: Vec<String>,
    #[serde(default = "default_large_file_warn")]
    pub large_file_warn_threshold: String,
    /// The copy requirement every unit starts from — the bottom layer of
    /// `policy::resolve`, which an `[[archive_sets]]` entry's `min_copies`
    /// overrides. Named `min_copies_for_tape_only` before issue #348; the
    /// old name is refused at load with the rename to make.
    #[serde(default = "default_min_copies")]
    pub min_copies: i32,
    /// How many distinct locations a TAPE-ONLY unit's copies must span (a
    /// unit that is not tape-only has no such floor; an archive set names
    /// places with `required_locations` instead). Named
    /// `min_locations_for_tape_only` before issue #348.
    #[serde(default = "default_min_locations")]
    pub min_locations: i32,
    /// ADR-0006: how many WAREHOUSE copies a unit should carry, as the
    /// bottom layer of the three-level policy chain. 0 means "tape only is
    /// fine" — LTO is the primary line and the irreplaceable core earns
    /// the extra leg, so this is opt-in, per class, not fleet-wide.
    #[serde(default)]
    pub warehouse_copies: i64,
    /// How many days a copy may go without a passing full `volume verify`
    /// before `audit` calls it overdue (`verify_age`), as the bottom layer of
    /// the policy chain: an `[[archive_sets]]` entry's `verify_interval_days`
    /// overrides it, and a dotfile cannot set it. 365 when the key is absent
    /// (ADR-0012 2026-10-15 item 66, 2026-10-16 item 75; issue #453), so every
    /// catalog is checked without configuration; `config show` of a file that
    /// names it and `config check` state the value in force. At least 1
    /// ([`validate_verify_interval_days`]): there is deliberately no value
    /// that switches the clock off (a very large number comes closest).
    #[serde(default = "default_verify_interval_days")]
    pub verify_interval_days: i64,
    /// Per-location copy targets (#493, ADR-0012 items 149, 156), as the
    /// bottom layer of the policy chain: a map of location name to how many
    /// copies each unit should hold there. An `[[archive_sets]]` entry's
    /// `copies_at` (or its `required_locations`), then a unit's dotfile
    /// `[policy.copies_at]`, replaces it whole: the most specific layer that
    /// sets the map wins entirely. Empty when the key is absent, which sets
    /// no target, and then not written back, so `init`'s file is unchanged.
    /// Each count is 0 or more ([`validate_copies_at`]); whether each name is
    /// a registered location is checked against the catalog when a unit's
    /// policy is resolved (`policy::resolve`). Last in the struct, so a
    /// serialized `[defaults]` puts the table after the plain keys.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub copies_at: BTreeMap<String, i64>,
    /// How many days may pass after the newest recorded heir drill
    /// (`drill record`) before `audit` warns (`drill_age`; D18, ADR-0012
    /// item 247). Absent means [`DEFAULT_DRILL_INTERVAL_DAYS`]; at least 1
    /// ([`validate_drill_interval_days`]). Not written back when absent, so
    /// `init`'s file is unchanged. Read it through [`Defaults::drill_interval_days`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drill_interval_days: Option<i64>,
}

/// The `[defaults] drill_interval_days` in force when the key is absent: a
/// year (D18).
pub const DEFAULT_DRILL_INTERVAL_DAYS: i64 = 365;

impl DefaultsConfig {
    /// The drill interval in force: the key, or [`DEFAULT_DRILL_INTERVAL_DAYS`].
    pub fn drill_interval_days(&self) -> i64 {
        self.drill_interval_days
            .unwrap_or(DEFAULT_DRILL_INTERVAL_DAYS)
    }
}

/// A `drill_interval_days`: at least one day. At 0 or below every drill is
/// always overdue, an off switch wearing an interval's clothes.
pub fn validate_drill_interval_days(days: i64) -> std::result::Result<(), String> {
    if days >= 1 {
        Ok(())
    } else {
        Err(
            "must be >= 1 (how many days may pass after the newest recorded heir drill \
             before `audit` warns that one is due)"
                .to_string(),
        )
    }
}

/// The `[defaults] verify_interval_days` in force when the key is absent: a
/// year (ADR-0012 item 66, issue #453).
pub const DEFAULT_VERIFY_INTERVAL_DAYS: i64 = 365;

fn default_verify_interval_days() -> i64 {
    DEFAULT_VERIFY_INTERVAL_DAYS
}

fn default_slice_size() -> String {
    // Ratified 2026-10-06 (ADR-0012, amendment 2026-10-06; was 10G from
    // 2026-07-22, docs/design/v2-open-questions.md §1.3). `slice_size` is an exact
    // per-slice cut and a per-unit max; 1G ≈ 2,300 slices per LTO-6 tape. A
    // slice is the unit that must still fit after the drive's early warning
    // once a short seal exists (#420), and the most a single-file restore or a
    // damage event costs. Full slices carry zero padding (a multiple of the
    // 512 KiB block). Per-class overrides ride the policy chain (#35).
    "1G".to_string()
}
fn default_compression() -> String {
    "none".to_string()
}
fn default_checksum_mode() -> String {
    "mtime_size".to_string()
}
fn default_true() -> bool {
    true
}
fn default_large_file_warn() -> String {
    "100G".to_string()
}
fn default_min_copies() -> i32 {
    2
}
fn default_min_locations() -> i32 {
    2
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            slice_size: default_slice_size(),
            compression: default_compression(),
            compression_level: None,
            checksum_mode: default_checksum_mode(),
            encrypt: true,
            preserve_xattrs: true,
            preserve_acls: true,
            dirty_on_metadata_change: false,
            // ADR-0012 item 252 (#542): no file is left out unless the
            // operator names the pattern. The old list (`*.nfo`, `Thumbs.db`,
            // `.DS_Store`, `*.tmp`) was a guess about what is junk.
            global_excludes: Vec::new(),
            large_file_warn_threshold: default_large_file_warn(),
            min_copies: default_min_copies(),
            min_locations: default_min_locations(),
            warehouse_copies: 0,
            verify_interval_days: DEFAULT_VERIFY_INTERVAL_DAYS,
            copies_at: BTreeMap::new(),
            drill_interval_days: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagingConfig {
    #[serde(default = "default_staging_dir")]
    pub directory: String,
    /// How many units `stage create`, `collection run` and first-run stage
    /// at once (issue #368); `stage create --jobs` and `collection run
    /// --jobs` override it. 1 stages one unit after another.
    #[serde(default = "default_stage_jobs")]
    pub jobs: usize,
}

fn default_stage_jobs() -> usize {
    crate::staging::jobs::DEFAULT_JOBS
}

/// Issue #140: this was `/mnt/staging`, a path that does not exist on a
/// stock machine and is root-owned where it does. `config check` has warned
/// about it since #62 — but a default that is always wrong makes a warning
/// into noise, and `init` was writing it into every fresh config.
///
/// `<tapectl home>/staging` at least exists and is writable by the user who
/// ran `init`, which creates it with the same 0700 discipline as the rest of
/// the home. This free function cannot see `--home`/`TAPECTL_HOME` (it is a
/// serde default, invoked with no context), so it answers for the DEFAULT
/// home; `init` overwrites it with the real one before saving.
///
/// 2.6.0: it is the answer only for a config built in memory. A config read
/// from a file that omits `[staging] directory` gets `<state>/staging` of
/// that file's own layout ([`Config::place_default_staging`]), which for a
/// config in `~/.tapectl` is this same folder and for any other is not a
/// `~/.tapectl` that the archive does not live in.
fn default_staging_dir() -> String {
    default_home()
        .join("staging")
        .to_string_lossy()
        .into_owned()
}

impl Default for StagingConfig {
    fn default() -> Self {
        Self {
            directory: default_staging_dir(),
            jobs: default_stage_jobs(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryConfig {
    #[serde(default)]
    pub watch_roots: Vec<String>,
}

/// One media-collection root (`docs/design/v2-open-questions.md` §11): a
/// folder=unit factory over existing unit machinery, batch-synced and
/// batch-written instead of ceremonially `unit init`'d one at a time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionConfig {
    /// Collection name — also the unit-name prefix collection sync assigns
    /// (`"{name}/{relative_path}"`), so units stay unique across collections.
    pub name: String,
    /// Root directory to walk.
    pub root: String,
    /// Tenant new units are registered under.
    pub tenant: String,
    /// Depth at which child folders become atomic units (1 = immediate
    /// children; 2 = grandchildren, e.g. show/season shapes).
    #[serde(default = "default_unit_depth")]
    pub unit_depth: usize,
    /// Walk-level excludes (glob, matched against the unit folder's own
    /// basename) — on top of `defaults.global_excludes`, which apply inside
    /// units at stage time. E.g. `"*.partial"` to skip an in-flight copy.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Policy binding (slice size, min_copies, …) for units this collection
    /// registers. `None` falls through to system defaults, same as manual
    /// `unit init` without `--archive-set`.
    #[serde(default)]
    pub archive_set: Option<String>,
    /// `true` (default): register new units with a `.tapectl-unit.toml`
    /// (uuid identity, rename-proof). `false`: path-keyed identity for
    /// read-only sources that can't be written to — trades away rename
    /// robustness for zero on-disk footprint.
    #[serde(default = "default_true")]
    pub dotfiles: bool,
    /// A shell command `collection run` runs once, before it snapshots or
    /// stages any unit, to take a read-only snapshot of `root` (LVM, btrfs,
    /// ZFS, a bind mount). It runs under `sh -c` as the user tapectl runs as,
    /// with `TAPECTL_COLLECTION` (this collection's name) and
    /// `TAPECTL_COLLECTION_ROOT` (the root, canonical) in its environment, and
    /// must print one line on stdout: the absolute path of the snapshot, which
    /// mirrors `root`. The run's snapshot and stage then read
    /// `<that path>/<unit's path relative to root>` while every recorded path
    /// stays the unit's real one (ADR-0012 2026-10-16 item 75, issue #455).
    /// A command that fails, or prints anything else, refuses the run before
    /// any unit is read. `config check` validates the key and runs nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_command: Option<String>,
    /// A shell command `collection run` runs once its staging is over,
    /// whether it succeeded or not, to drop the snapshot `snapshot_command`
    /// took: the same environment plus `TAPECTL_SNAPSHOT_PATH`. Best effort:
    /// a failure is a warning, never a reason to fail the run. Needs
    /// `snapshot_command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_command: Option<String>,
}

fn default_unit_depth() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionConfig {
    #[serde(default = "default_utilization_threshold")]
    pub utilization_threshold: f64,
    #[serde(default = "default_tape_only_safety")]
    pub tape_only_safety_multiplier: i32,
}

fn default_utilization_threshold() -> f64 {
    0.50
}
fn default_tape_only_safety() -> i32 {
    2
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            utilization_threshold: default_utilization_threshold(),
            tape_only_safety_multiplier: default_tape_only_safety(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_log_format")]
    pub format: String,
}

/// Issue #172: `main.rs`'s tracing subscriber ran at a hardcoded WARN
/// threshold (see its own doc comment on why — a fresh install must not
/// bury a command's own `--json` output under routine info-level noise)
/// while these keys sat in every `init`-written config doing nothing. Now
/// that they are wired, the default has to reproduce that pre-#172
/// behaviour exactly, or shipping the wiring is itself a silent verbosity
/// change for every existing and future install.
fn default_log_level() -> String {
    "warn".to_string()
}
/// `tracing_subscriber::fmt`'s own default formatter is called "full" (its
/// type is `tracing_subscriber::fmt::format::Full`) — matching that name
/// here, rather than picking a new default like the pre-#172 "json", is
/// what makes an unwired-to-wired upgrade a no-op for anyone not already
/// setting this key.
fn default_log_format() -> String {
    "full".to_string()
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: default_log_format(),
        }
    }
}

/// `logging.level` values `main.rs`'s tracing subscriber accepts — every
/// variant `tracing::Level` has. Validated at config load (ADR-0012 "closed-
/// set values are validated at load", issue #171/#172) rather than left to
/// silently fall back to a default inside [`LoggingConfig::tracing_level`].
pub const VALID_LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];

pub fn validate_log_level(value: &str) -> std::result::Result<(), String> {
    validate_closed_set("level", value, VALID_LOG_LEVELS)
}

/// `logging.format` values `main.rs`'s tracing subscriber accepts — the
/// four formatter names `tracing_subscriber::fmt::SubscriberBuilder`
/// exposes as builder methods (`.compact()`, `.pretty()`, `.json()`, and
/// "full" for none of the three — its own default).
pub const VALID_LOG_FORMATS: &[&str] = &["full", "compact", "pretty", "json"];

pub fn validate_log_format(value: &str) -> std::result::Result<(), String> {
    validate_closed_set("format", value, VALID_LOG_FORMATS)
}

/// LTO generations a `[[backends.lto]]` entry may declare — the boundary
/// `drive add` and `config check`/`Config::load` (via
/// [`Config::size_problems`]) both police (issue #186, ADR-0010 decision 1: a
/// drive declares only the one generation it IS).
///
/// Narrower than raw [`crate::media::Generation::parse`], which the
/// cartridge/medium side (`cartridge register --generation`, and the
/// medium-declaring `--generation` on `volume init`/`volume plan`) still
/// calls directly and keeps accepting `"LTO-7-M8"`: LTO-7 Type M is a real
/// medium format — an LTO-7 cartridge written at M8 density — not a drive
/// model; no drive IS an LTO-7-M8. A `[[backends.lto]]` entry declared that
/// way parses fine but then `crate::media::Generation::can_write(Lto7M8, _)`
/// is `false` for every medium (see `media.rs`), so the backend could never
/// write a single tape and every `volume init` on it would refuse. The drive
/// that writes Type M cartridges declares `LTO-8`
/// (`can_write(Lto8, Lto7M8)` is `true`).
///
/// One function so `drive add` and the config load/check path state this
/// refusal once, not as two messages that can drift.
pub fn validate_drive_generation(value: &str) -> std::result::Result<(), String> {
    let generation = crate::media::Generation::parse(value).ok_or_else(|| {
        format!("{value:?} is not a recognised LTO generation (e.g. LTO-6, LTO-7, LTO-8)")
    })?;
    if generation == crate::media::Generation::Lto7M8 {
        return Err(format!(
            "{value:?} is a cartridge format, not a drive generation: LTO-7 Type M is an \
             LTO-7 cartridge written at M8 density, and the drive that writes it declares \
             \"LTO-8\", not \"LTO-7-M8\". Use LTO-8 for the drive; LTO-7-M8 remains a valid \
             medium generation elsewhere (e.g. `cartridge register --generation LTO-7-M8`)."
        ));
    }
    Ok(())
}

impl LoggingConfig {
    /// Translate the validated `level` string into a `tracing::Level`
    /// (issue #172 — `main.rs` builds the actual subscriber from this).
    ///
    /// `Config::load`'s `validate_closed_sets` already rejects any value
    /// outside [`VALID_LOG_LEVELS`] before this is ever called on a loaded
    /// config, so the wildcard arm is not a second, silent gate on bad user
    /// input — it exists only for a `LoggingConfig` built directly (e.g.
    /// `Config::default()`, which `main.rs` uses to bootstrap tracing before
    /// any config file has been read).
    pub fn tracing_level(&self) -> tracing::Level {
        match self.level.as_str() {
            "trace" => tracing::Level::TRACE,
            "debug" => tracing::Level::DEBUG,
            "info" => tracing::Level::INFO,
            "error" => tracing::Level::ERROR,
            _ => tracing::Level::WARN,
        }
    }
}

impl Config {
    /// The smallest `post_warning_bytes` among the configured LTO drives
    /// that declare one; `None` when none does (nothing is checked then). A
    /// value that does not parse is skipped here: `size_problems` reports it.
    pub fn smallest_post_warning_room(&self) -> Option<PostWarningRoom> {
        self.backends
            .lto
            .iter()
            .filter_map(|b| match b.post_warning_room_bytes() {
                Ok(Some(bytes)) => Some(PostWarningRoom {
                    backend: b.name.clone(),
                    text: b.post_warning_bytes.clone().unwrap_or_default(),
                    bytes,
                }),
                _ => None,
            })
            .min_by_key(|r| r.bytes)
    }

    /// Issue #479, ADR-0012 2026-10-17 item 100: the refusal of a slice size
    /// that cannot be sealed past the drive's early warning. A slice plus the
    /// seal must fit in HALF of the smallest measured post-warning room;
    /// `what` names where the slice size came from (`defaults.slice_size`,
    /// or the unit it was resolved for). `None` when it fits, or when no
    /// drive declares a room.
    ///
    /// The default-profile form of [`Config::slice_cap_problem_for`], which
    /// [`Config::slice_cap_problems`] (the file-level check behind `config
    /// check` and `config set`) and `stage create` (which holds the slice
    /// size the unit's dotfile, archive set and `[defaults]` resolve to)
    /// both go through, so the two cannot disagree. Only tests call this
    /// wrapper itself.
    pub fn slice_cap_problem(&self, what: &str, slice_bytes: u64) -> Option<String> {
        self.slice_cap_problem_for(what, slice_bytes, None)
    }

    /// [`Config::slice_cap_problem`] for a `slice_size` of `slice_size` bytes
    /// cut for a staging that packs with `packed` (an algorithm's name), or
    /// not (`None`). A packed slice can be larger on tape than its cut, so it
    /// is held to `slice_size` plus the algorithm's stated worst growth
    /// (`volume-format-v3.md` §3.4). The advice is the largest `slice_size`
    /// that is accepted when set (#588): a multiple of 512 that passes this
    /// same cap.
    pub fn slice_cap_problem_for(
        &self,
        what: &str,
        slice_size: u64,
        packed: Option<&str>,
    ) -> Option<String> {
        let room = self.smallest_post_warning_room()?;
        let half = room.bytes / 2;
        let is_packed = packed.is_some();
        let judged = cap_bytes_for(slice_size, is_packed);
        let needed = slice_bytes_on_tape(judged) + SEAL_ALLOWANCE_BYTES;
        if needed <= half {
            return None;
        }
        let binary =
            |b: u64| crate::util::format_bytes_binary(i64::try_from(b).unwrap_or(i64::MAX));
        let advice = match max_settable_slice_size_within(half, is_packed) {
            Some(max) => format!(
                "Set slice_size = {max} ({}; the largest multiple of 512 bytes that fits)",
                binary(max)
            ),
            None => "Even the seal alone does not fit, so no slice size can; check the \
                     measured figure"
                .to_string(),
        };
        let growth = match packed {
            Some(algorithm) => format!(
                " plus {algorithm}'s stated worst growth ({} bytes) = {judged} bytes",
                judged - slice_size
            ),
            None => String::new(),
        };
        Some(format!(
            "{what} = {} ({slice_size} bytes){growth} is too large for backends.lto[\"{}\"].\
             post_warning_bytes = {} ({} bytes): a slice (which takes {needed_slice} bytes on \
             tape once age has encrypted it and the writer has padded it to blocks) plus the \
             seal ({seal} bytes allowed) must fit in half of that room, {half} bytes, so a \
             tape can still be sealed after the drive's early warning (ADR-0012 item 100). \
             {advice}, or measure the room again with scripts/lto-profile.sh and correct \
             post_warning_bytes.",
            binary(slice_size),
            room.backend,
            room.text,
            room.bytes,
            needed_slice = slice_bytes_on_tape(judged),
            seal = SEAL_ALLOWANCE_BYTES,
        ))
    }

    /// Issue #479 (ADR-0012 2026-10-17 item 100): the file-level half of the
    /// slice cap. With a measured post-warning room configured, `[defaults]`'s
    /// `slice_size` and every `[[archive_sets]]` entry's must leave a slice and
    /// the seal inside half of it ([`Config::slice_cap_problem`]). A slice size
    /// that does not parse is [`Config::size_problems`]'s to report and is
    /// skipped here.
    ///
    /// **Deliberately not a load problem.** `slice_size` is a staging setting;
    /// a config that breaks the cap must still load, so that `restore`,
    /// `volume verify`, `volume read-slices`, `catalog rebuild` and every other
    /// command that never cuts a slice keeps working (a staging setting must
    /// never block reading a tape in an emergency). `config check` reports
    /// these as errors and exits non-zero, `config set` refuses an edit that
    /// adds one, and `stage create` refuses the slice size in force for a unit.
    pub fn slice_cap_problems(&self, path: &Path) -> Vec<String> {
        let mut problems = Vec::new();
        if self.smallest_post_warning_room().is_none() {
            return problems;
        }
        // #588: the cap `stage create` applies, so a `slice_size` this check
        // passes is never refused there: a level that packs is held to the
        // packed bound.
        let packs = |c: &str| matches!(c, "gzip" | "xz" | "zstd").then_some(c.to_string());
        let mut check = |what: String, text: &str, compression: &str| {
            if let Ok(bytes) = crate::staging::parse_size_to_bytes(text) {
                if bytes > 0 {
                    let packed = packs(compression);
                    if let Some(msg) =
                        self.slice_cap_problem_for(&what, bytes as u64, packed.as_deref())
                    {
                        problems.push(format!("{}: {msg}", path.display()));
                    }
                }
            }
        };
        check(
            "defaults.slice_size".to_string(),
            &self.defaults.slice_size,
            &self.defaults.compression,
        );
        for (i, as_cfg) in self.archive_sets.iter().enumerate() {
            if let Some(s) = &as_cfg.slice_size {
                check(
                    format!("archive_sets[{i}] (\"{}\").slice_size", as_cfg.name),
                    s,
                    as_cfg
                        .compression
                        .as_deref()
                        .unwrap_or(&self.defaults.compression),
                );
            }
        }
        problems
    }

    /// This config with every `[[backends.lto]]` block's
    /// [`LtoBackendConfig::fill_ceiling`] replaced by `ceiling` — the
    /// `--fill-ceiling` flag (issue #391: "overridable per write"). Applied
    /// to every block because a command resolves its drive later, by
    /// device; the flag means "for this command, fill to this fraction",
    /// whichever drive that turns out to be. `None` returns the config as is.
    pub fn with_fill_ceiling(&self, ceiling: Option<f64>) -> Config {
        let mut cfg = self.clone();
        if let Some(c) = ceiling {
            for b in &mut cfg.backends.lto {
                b.fill_ceiling = c;
            }
        }
        cfg
    }

    /// Issue #431: fill every `[[backends.lto]]` entry that declares no
    /// `device_sg` from the sg node the kernel binds to its `device_tape`
    /// ([`crate::tape::drive_identity::fill_derived_sg`]; sysfs only, nothing
    /// opened). Returns the names of the backends it filled. An entry whose
    /// binding cannot be proven stays empty and is refused by name where it
    /// is needed ([`crate::tape::drive_identity::sg_pairing_problem`]) — load
    /// itself never fails over it, so a drive that is not attached does not
    /// stop `report`, `restore` or `config check`.
    ///
    /// Idempotent, and run by every loader ([`Config::load`],
    /// [`Config::load_tolerating_backend_ambiguity`], [`Config::from_text`]);
    /// `config check` calls it on the lenient parse of a file that does not
    /// load, which never passed through them.
    pub fn fill_derived_sg_nodes(&mut self) -> Vec<String> {
        self.backends
            .lto
            .iter_mut()
            .filter_map(|b| crate::tape::drive_identity::fill_derived_sg(b).then(|| b.name.clone()))
            .collect()
    }

    /// [`Config::fill_derived_sg_nodes`] under a fake sysfs root, for tests.
    #[cfg(test)]
    pub(crate) fn fill_derived_sg_nodes_under(&mut self, root: &Path) -> Vec<String> {
        self.backends
            .lto
            .iter_mut()
            .filter_map(|b| {
                crate::tape::drive_identity::fill_derived_sg_under(root, b).then(|| b.name.clone())
            })
            .collect()
    }

    /// Load config from file, falling back to defaults.
    ///
    /// Every check here is load-bearing (see each validator's own doc
    /// comment) — this is the ONLY loader a write path may ever use.
    /// [`Config::load_tolerating_backend_ambiguity`] is this function minus
    /// exactly the backend-collision check, for the narrow, named set of
    /// read/repair commands that can prove they never need it (issue #261);
    /// see that function's doc and `main.rs`'s dispatch for the full
    /// reasoning. Do not weaken what THIS function checks to solve that
    /// problem — add a sibling instead, the way issue #233's
    /// `db::open_for_repair` sits beside `db::open` rather than changing it.
    pub fn load(path: &Path) -> Result<Self> {
        let config = Self::load_without_backend_check(path)?;
        config.validate_backends(path)?;
        Ok(config)
    }

    /// [`Config::load`] on text already in hand: every check `load` makes,
    /// with `path` naming the file in the messages but never read. This is
    /// how `config set`/`add`/`remove` (issue #143) validate an edited file
    /// as every reader would, BEFORE it is written — the same definition of
    /// a valid config, not a second one.
    pub fn from_text(content: &str, path: &Path) -> Result<Self> {
        let config = Self::from_text_without_backend_check(content, path)?;
        config.validate_backends(path)?;
        Ok(config)
    }

    /// [`Config::load`] minus its backend-collision check
    /// ([`Config::validate_backends`]) — issue #261.
    ///
    /// `validate_backends` decides whether two `[[backends.lto]]` entries
    /// collide by calling `std::fs::canonicalize` on both `device_tape`
    /// values (via [`device_matches`]), so whether it fires depends on what
    /// `/dev` looks like at the instant it runs — CLAUDE.md's own warning:
    /// "DEVICE NUMBERING IS NOT STABLE ... a reboot can hand it /dev/nst0."
    /// That refusal is load-bearing for the WRITE path: it is what makes
    /// `resolve_lto_backend`'s `.find(...)` (issue #222) fail loudly instead
    /// of silently picking whichever backend happens to be first — possibly
    /// the real production drive instead of the mhvtl one a renumbering
    /// displaced onto the same device. Nothing here weakens that; `load`
    /// above still calls it unconditionally.
    ///
    /// But a command that never resolves an LTO backend for a write gets
    /// zero protection from that check and all of the fragility: transient
    /// `/dev` state can make it fail to start at all, with no repair path —
    /// the exact asymmetry issue #233 already closed for the database
    /// (`db::open_for_repair`, reached only for the one named, repairable
    /// failure). This is the config-side counterpart: reached only by the
    /// named, conservative command set `main.rs` dispatches through it
    /// (`restore`, `catalog` [rebuild resolves its device leniently, via
    /// `resolve_device`, on purpose], `report`, `audit`, `db backup`, and
    /// `db fsck --repair` — none of which can reach `resolve_lto_backend`;
    /// see `main.rs`'s own comment for the per-command proof), never a
    /// general replacement for `load`.
    ///
    /// Every OTHER refusal `Config::load` makes still applies, unchanged:
    /// a missing file, stale renamed fields, a structural TOML error, and
    /// every [`Config::validate_sizes`] / [`Config::validate_closed_sets`] /
    /// [`Config::validate_ranges`] problem. This is not a second, more
    /// lenient definition of "valid config" (that trap is exactly why this
    /// is a sibling of `load` sharing its body, not a filtered read of
    /// [`Config::semantic_problems`], which `policy::lenient_config` uses
    /// for `config check` and would silently also swallow a bad
    /// `compaction.utilization_threshold` or an unknown key) — it is the
    /// same definition, missing one specific, narrowly-scoped check.
    pub fn load_tolerating_backend_ambiguity(path: &Path) -> Result<Self> {
        Self::load_without_backend_check(path)
    }

    /// Shared body of [`Config::load`] and
    /// [`Config::load_tolerating_backend_ambiguity`]: parse, plus every
    /// validator except [`Config::validate_backends`], which each caller
    /// applies (or deliberately doesn't) itself.
    fn load_without_backend_check(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(TapectlError::ConfigNotFound(path.display().to_string()));
        }
        let content = std::fs::read_to_string(path)?;
        Self::from_text_without_backend_check(&content, path)
    }

    /// Parse and validate `content` as the file at `path`, minus
    /// [`Config::validate_backends`] — the body [`Config::load`],
    /// [`Config::load_tolerating_backend_ambiguity`] and
    /// [`Config::from_text`] share.
    fn from_text_without_backend_check(content: &str, path: &Path) -> Result<Self> {
        // Issue #171 / ADR-0012: every section now carries
        // `#[serde(deny_unknown_fields)]`, so a typo anywhere in the file —
        // not just `[[backends.lto]]` — fails here by name, naming the FILE
        // too so `config check` and the operator can find it.
        let mut config: Config = toml::from_str(content)
            .map_err(|e| TapectlError::Config(format!("{}: {e}", path.display())))?;
        // `[paths]` first: it says where everything else is, and the staging
        // default below is placed by it.
        config.validate_paths(path)?;
        config.place_default_staging(content, path);
        // Issue #431: a backend without `device_sg` gets the node the kernel
        // binds to its `device_tape`, before any reader sees the config.
        config.fill_derived_sg_nodes();
        config.source_file = Some(path.to_path_buf());
        config.validate_sizes(path)?;
        config.validate_closed_sets(path)?;
        config.validate_ranges(path)?;
        Ok(config)
    }

    /// This config's own file, where its `[paths]` puts something elsewhere
    /// ([`TapectlPaths::is_split`]); `None` for a single folder, whose
    /// messages keep the words they always had, and for a config built in
    /// memory.
    pub fn split_file(&self) -> Option<&Path> {
        let (file, layout) = (self.source_file.as_deref()?, self.paths.as_ref()?);
        self.settled_split
            .unwrap_or_else(|| TapectlPaths::with_layout(file.to_path_buf(), layout).is_split())
            .then_some(file)
    }

    /// Take the layout this command resolved. The file alone cannot say it:
    /// under `--home DIR --config FILE` the home is `DIR`, not `FILE`'s
    /// folder, and the default staging folder is `DIR/staging`
    /// ([`TapectlPaths::default_staging_dir`]). Every command that uses or
    /// shows a loaded config asks this once, right after the load.
    pub fn settle_on(mut self, paths: &TapectlPaths) -> Self {
        if self.staging_defaulted {
            self.staging.directory = paths.default_staging_dir().to_string_lossy().into_owned();
        }
        self.settled_split = Some(paths.is_split());
        self
    }

    /// Refuse a `[paths]` value that is not an absolute path, by its typed
    /// refusal ([`PathsConfig::validate`]).
    fn validate_paths(&self, path: &Path) -> Result<()> {
        match &self.paths {
            Some(paths) => Ok(paths.validate(path)?),
            None => Ok(()),
        }
    }

    /// [`Config::validate_paths`]'s refusal as `config check` lists it, in
    /// the words `Config::load` raises it with.
    fn paths_problems(&self, path: &Path) -> Vec<String> {
        self.validate_paths(path)
            .err()
            .map(|e| e.to_string())
            .into_iter()
            .collect()
    }

    /// Give `[staging] directory` this file's own default, `<state>/staging`
    /// ([`TapectlPaths::default_staging_dir`]), when `content`, the text of
    /// the config at `path`, does not write the key.
    ///
    /// The serde default cannot see which file it is filling in, so it
    /// answers `$HOME/.tapectl/staging` for every one (issue #140). For a
    /// config in `~/.tapectl` that is this same folder. For any other it
    /// named, and the first stage then created, a `~/.tapectl` beside an
    /// archive that lives elsewhere, and an account that has a `~/.tapectl`
    /// is sent to it before the system config or the pointer is read
    /// (`docs/research/2026-12-27-install/03-program-paths.md`, risks 11
    /// and 12). The state folder is `[paths] state`, or the config's own
    /// folder: `--home DIR --config FILE` is the one case where that is not
    /// the home, and [`Config::settle_on`] puts it right.
    pub(crate) fn place_default_staging(&mut self, content: &str, path: &Path) {
        let written = content
            .parse::<toml::Table>()
            .ok()
            .and_then(|doc| doc.get("staging")?.get("directory").map(|_| ()))
            .is_some();
        self.staging_defaulted = !written;
        if !written {
            let layout = self.paths.clone().unwrap_or_default();
            self.staging.directory = TapectlPaths::with_layout(path.to_path_buf(), &layout)
                .default_staging_dir()
                .to_string_lossy()
                .into_owned();
        }
    }

    /// Reject unparseable size strings (issue #59) at config-load time,
    /// rather than letting a bad value silently become 0 bytes or the wrong
    /// magnitude downstream in capacity math / bin-packing. Every
    /// size-typed field is named in its own error so the operator can find
    /// it without grepping the TOML: `defaults.slice_size`,
    /// `defaults.large_file_warn_threshold`, and each configured LTO
    /// backend's `enospc_buffer`/`capacity_override`.
    ///
    /// Also rejects an unparseable, or drive-illegal, `backends.lto[].generation`
    /// (ADR-0010) via [`validate_drive_generation`] — every capacity and
    /// compatibility decision downstream reads this via
    /// `crate::media::Generation::parse`, so a bad value should fail loudly
    /// here rather than downstream as a confusing `None`, and `"LTO-7-M8"`
    /// (a real medium format, never a drive) is refused by name rather than
    /// producing a backend on which every `volume init` refuses (issue #186).
    ///
    /// `backends.lto[].block_size`, `.hardware_compression` and
    /// `packing.min_free_for_append` used to be size/bool-typed strings here
    /// too. They are gone (spec W4): a config still carrying one is rejected
    /// by name in [`Config::load`]'s stale-field pre-scan, which is a
    /// sharper answer than validating a value nothing acts on.
    ///
    /// Every error names `path` too (issue #171 fix item 4), so `config
    /// check` and an operator staring at more than one config file can tell
    /// which one is wrong without re-deriving it from context.
    fn validate_sizes(&self, path: &Path) -> Result<()> {
        match self.size_problems(path).into_iter().next() {
            None => Ok(()),
            Some(msg) => Err(TapectlError::Config(msg)),
        }
    }

    /// Every size/generation problem [`Config::validate_sizes`] would reject,
    /// collected instead of short-circuited at the first — issue #173's
    /// lenient path for `config check` (`policy::lenient_config`) needs to
    /// report every one of these in a single run, not just whichever
    /// `Config::load` happened to hit first. `validate_sizes` above is now a
    /// thin wrapper over this so the two can never disagree about what a
    /// valid size/generation looks like: this is the single place either
    /// path reads.
    ///
    /// Message text is byte-identical to what `validate_sizes` used to build
    /// inline, so `Config::load`'s own error strings (and every test that
    /// pins a substring of one) are unaffected by this refactor.
    pub(crate) fn size_problems(&self, path: &Path) -> Vec<String> {
        let mut problems = Vec::new();
        match crate::staging::parse_size_to_bytes(&self.defaults.slice_size) {
            Err(e) => problems.push(format!("{}: defaults.slice_size = {e}", path.display())),
            Ok(bytes) => {
                if let Some(e) = slice_size_block_problem(bytes) {
                    problems.push(format!(
                        "{}: defaults.slice_size = {:?}: {e}",
                        path.display(),
                        self.defaults.slice_size
                    ));
                }
            }
        }
        if let Some(e) = level_problem(&self.defaults.compression, self.defaults.compression_level)
        {
            problems.push(format!("{}: defaults.{e}", path.display()));
        }
        if let Err(e) =
            crate::staging::parse_size_to_bytes(&self.defaults.large_file_warn_threshold)
        {
            problems.push(format!(
                "{}: defaults.large_file_warn_threshold = {e}",
                path.display()
            ));
        }
        for (i, backend) in self.backends.lto.iter().enumerate() {
            if let Err(e) = validate_drive_generation(&backend.generation) {
                problems.push(format!(
                    "{}: backends.lto[{i}] (\"{}\").generation: {e}",
                    path.display(),
                    backend.name
                ));
            }
            if let Some(cap) = &backend.capacity_override {
                if let Err(e) = crate::media::parse_capacity_to_bytes(cap) {
                    problems.push(format!(
                        "{}: backends.lto[{i}] (\"{}\").capacity_override = {e}",
                        path.display(),
                        backend.name
                    ));
                }
            }
            if let Err(e) = crate::staging::parse_size_to_bytes(&backend.enospc_buffer) {
                problems.push(format!(
                    "{}: backends.lto[{i}] (\"{}\").enospc_buffer = {e}",
                    path.display(),
                    backend.name
                ));
            }
            if let Err(e) = backend.post_warning_room_bytes() {
                problems.push(format!(
                    "{}: backends.lto[{i}] (\"{}\").post_warning_bytes = {e}",
                    path.display(),
                    backend.name
                ));
            }
        }
        // Issue #215 finding 2: an `[[archive_sets]]` entry's `slice_size`
        // used to be validated only at `archive-set sync` time
        // (`cli::archive_set::ArchiveSetCommands::Sync`), never at
        // `Config::load`/`config check` — so a malformed value here looked
        // clean to `config check` and only failed later, all-or-nothing, at
        // `sync`. Same parser (`crate::staging::parse_size_to_bytes`) as
        // `defaults.slice_size` above and the one `sync` already calls
        // (issue #200's rule: one parser per field, never a second one).
        for (i, as_cfg) in self.archive_sets.iter().enumerate() {
            if let Some(s) = &as_cfg.slice_size {
                match crate::staging::parse_size_to_bytes(s) {
                    Err(e) => problems.push(format!(
                        "{}: archive_sets[{i}] (\"{}\").slice_size = {e}",
                        path.display(),
                        as_cfg.name
                    )),
                    Ok(bytes) => {
                        if let Some(e) = slice_size_block_problem(bytes) {
                            problems.push(format!(
                                "{}: archive_sets[{i}] (\"{}\").slice_size = {s:?}: {e}",
                                path.display(),
                                as_cfg.name
                            ));
                        }
                    }
                }
            }
            // A level is judged against the set's own algorithm when it names
            // one; otherwise against the algorithm a unit resolves, at stage.
            if let (Some(c), Some(_)) = (&as_cfg.compression, as_cfg.compression_level) {
                if let Some(e) = level_problem(c, as_cfg.compression_level) {
                    problems.push(format!(
                        "{}: archive_sets[{i}] (\"{}\").{e}",
                        path.display(),
                        as_cfg.name
                    ));
                }
            }
        }
        let origin = format!("{}: defaults.global_excludes", path.display());
        problems.extend(
            self.defaults
                .global_excludes
                .iter()
                .filter_map(|p| crate::staging::exclude::pattern_problem(p, &origin)),
        );
        for c in &self.collections {
            let origin = format!("{}: collections \"{}\" exclude", path.display(), c.name);
            problems.extend(
                c.exclude
                    .iter()
                    .filter_map(|p| crate::staging::exclude::pattern_problem(p, &origin)),
            );
        }
        problems
    }

    /// The exclusion patterns of `[defaults] global_excludes` and each
    /// collection's `exclude` that can never match
    /// ([`crate::staging::exclude::dead_pattern_note`]; review 15 B6-5,
    /// X3-7): `config check` notes them, and a command that loads the file
    /// warns of them. Never a refusal.
    pub fn dead_pattern_notes(&self) -> Vec<String> {
        let mut notes: Vec<String> = self
            .defaults
            .global_excludes
            .iter()
            .filter_map(|p| {
                crate::staging::exclude::dead_pattern_note(p, "defaults.global_excludes")
            })
            .collect();
        for c in &self.collections {
            let origin = format!("collections[{}].exclude", c.name);
            notes.extend(
                c.exclude
                    .iter()
                    .filter_map(|p| crate::staging::exclude::dead_pattern_note(p, &origin)),
            );
        }
        notes
    }

    /// ADR-0012 "closed-set values are validated at load" (issue #171):
    /// `[defaults].compression` / `.checksum_mode` used to accept any
    /// string even though the archive-set path already validates the same
    /// two fields (`cli::archive_set::validate_compression_capability`), so
    /// a typo here surfaced as a failure at stage time,
    /// hours later, or an opaque SQLite CHECK-constraint failure when a
    /// unit was finally written with a bad `checksum_mode`.
    ///
    /// `defaults.hash` is NOT checked here, and never will be: issue #172
    /// deletes it from `Config` outright (nothing ever read it) rather than
    /// validating a value nothing acts on — a stale config that still sets
    /// it is rejected earlier, by name, in [`stale_defaults_fields_message`].
    ///
    /// `logging.level`/`logging.format` get the same closed-set treatment
    /// here as `compression`/`checksum_mode` (issue #172, landing with or
    /// after #171): unlike `defaults.hash`, these two ARE wired — into
    /// `main.rs`'s tracing subscriber — so a bad value is a real, actionable
    /// mistake worth catching at load, not a decorative one worth deleting.
    fn validate_closed_sets(&self, path: &Path) -> Result<()> {
        match self.closed_set_problems(path).into_iter().next() {
            None => Ok(()),
            Some(msg) => Err(TapectlError::Config(msg)),
        }
    }

    /// Every closed-set problem [`Config::validate_closed_sets`] would
    /// reject, collected instead of short-circuited at the first — the same
    /// anti-drift wrapper relationship as [`Config::size_problems`], for the
    /// same reason (issue #173).
    pub(crate) fn closed_set_problems(&self, path: &Path) -> Vec<String> {
        let mut problems = Vec::new();
        if let Err(e) = validate_compression(&self.defaults.compression) {
            problems.push(format!("{}: defaults.compression: {e}", path.display()));
        }
        if let Err(e) = validate_checksum_mode(&self.defaults.checksum_mode) {
            problems.push(format!("{}: defaults.checksum_mode: {e}", path.display()));
        }
        if let Err(e) = validate_log_level(&self.logging.level) {
            problems.push(format!("{}: logging.level: {e}", path.display()));
        }
        if let Err(e) = validate_log_format(&self.logging.format) {
            problems.push(format!("{}: logging.format: {e}", path.display()));
        }
        // Issue #215 finding 2: `[defaults].compression`/`.checksum_mode`
        // get this closed-set treatment (issue #171), but the identically-
        // typed fields one section over, on each `[[archive_sets]]` entry,
        // did not — so `config check` passed a config whose archive set
        // `archive-set sync` would refuse outright (all-or-nothing, at sync
        // time, long after the operator's own "is my config right?" check
        // said yes). Reuses the exact validators `sync`'s own guard already
        // calls (`cli::archive_set::ArchiveSetCommands::Sync`) rather than
        // writing a third one (ADR-0012: one closed set, one validator).
        for (i, as_cfg) in self.archive_sets.iter().enumerate() {
            if let Some(c) = &as_cfg.compression {
                if let Err(e) = validate_compression(c) {
                    problems.push(format!(
                        "{}: archive_sets[{i}] (\"{}\").compression: {e}",
                        path.display(),
                        as_cfg.name
                    ));
                }
            }
            if let Some(m) = &as_cfg.checksum_mode {
                if let Err(e) = validate_checksum_mode(m) {
                    problems.push(format!(
                        "{}: archive_sets[{i}] (\"{}\").checksum_mode: {e}",
                        path.display(),
                        as_cfg.name
                    ));
                }
            }
        }
        problems
    }

    /// Reject `[compaction]` values outside the range their arithmetic can
    /// tolerate (issue #215 finding 1) — a separate collector from
    /// [`Config::closed_set_problems`] because these are continuous ranges,
    /// not finite string sets, but validated at load for the identical
    /// ADR-0012 reason: a value accepted here that misbehaves later is
    /// exactly the residue ADR-0012 exists to close.
    ///
    /// `tape_only_safety_multiplier` MULTIPLIES every copy floor of a
    /// `tape_only` unit, through the one rule `policy::coverage::copy_floor`
    /// (the copies, and the copies each named required location must hold —
    /// ADR-0012, 2026-10-07, items 15 and 34; 2026-10-12, items 43 and 46;
    /// never `min_locations`' count of distinct places) — it never replaces
    /// them. `0`
    /// zeroes every copy floor outright (each `copies < floor` guard goes
    /// vacuous), and a negative value is worse: the floor goes negative, so
    /// `copies < floor` is false for any non-negative count.
    /// The only value that preserves "multiply, never replace, never
    /// invert" is `>= 1` (`1` is a legitimate "no extra safety margin"
    /// choice — the ordinary `min_copies`/`required_locations` still
    /// apply unmultiplied; `0` is not the same thing, it deletes them).
    /// TOML deserializes this field as an `i32`, so a fractional value
    /// (e.g. `1.5`) is already refused by `toml::from_str` before this
    /// method ever runs — not re-validated here.
    ///
    /// `utilization_threshold` is compared against a volume's utilization:
    /// its live archive data as a share of its archive data, `live /
    /// (live + reclaimable)`, where reclaimable is the encrypted bytes of
    /// its `reclaimable`/`purged` snapshots — always in `[0, 1]`
    /// (`cli::report::CompactionRow::utilization`, shared by
    /// `cli::audit::compaction_findings` and `report
    /// compaction-candidates`, issue #353). A volume is a candidate when
    /// `utilization < threshold` AND it has any reclaimable data at all.
    /// `0` or a negative threshold makes that comparison always false — no
    /// volume is ever flagged, compaction-candidate detection is silently
    /// disabled — and a threshold above `1.0` is indistinguishable from
    /// `1.0`: both flag every volume with any reclaimable data, whatever its
    /// utilization. The valid range is `(0.0, 1.0]`; `1.0` is a legitimate
    /// "flag anything with any reclaimable space at all" choice, `0.0` is
    /// not a legitimate "never flag anything" choice — that is an off
    /// switch wearing a threshold's clothes, and it is refused by name so
    /// an operator who wants compaction detection off says so, rather
    /// than stumbling into silence.
    fn range_problems(&self, path: &Path) -> Vec<String> {
        let mut problems = Vec::new();
        let multiplier = self.compaction.tape_only_safety_multiplier;
        if multiplier < 1 {
            problems.push(format!(
                "{}: compaction.tape_only_safety_multiplier = {multiplier} must be >= 1 \
                 (it multiplies the tape-only copy/location requirement in \
                 `snapshot mark-reclaimable`; 0 zeroes that requirement and a negative \
                 value inverts the comparison that enforces it)",
                path.display()
            ));
        }
        let threshold = self.compaction.utilization_threshold;
        if !(threshold > 0.0 && threshold <= 1.0) {
            problems.push(format!(
                "{}: compaction.utilization_threshold = {threshold} must be > 0.0 and <= 1.0 \
                 (it is compared against a volume's live archive data as a share of its \
                 live plus reclaimable archive data, which never exceeds 1.0; 0 or negative \
                 silently disables compaction-candidate detection)",
                path.display()
            ));
        }
        // Issue #391: the fill ceiling multiplies the sole pre-flight capacity
        // defence. 0 refuses every write; above 1 plans past the end of tape.
        for (i, backend) in self.backends.lto.iter().enumerate() {
            if let Err(e) = validate_fill_ceiling(backend.fill_ceiling) {
                problems.push(format!(
                    "{}: backends.lto[{i}] (\"{}\").fill_ceiling: {e}",
                    path.display(),
                    backend.name
                ));
            }
        }
        // Issue #422: an archive set's verify interval below one day; issue
        // #453: the same bound on `[defaults]`'s.
        {
            let days = self.defaults.verify_interval_days;
            if let Err(e) = validate_verify_interval_days(days) {
                problems.push(format!(
                    "{}: defaults.verify_interval_days = {days} {e}",
                    path.display()
                ));
            }
        }
        // D18: the drill clock's interval.
        if let Some(days) = self.defaults.drill_interval_days {
            if let Err(e) = validate_drill_interval_days(days) {
                problems.push(format!(
                    "{}: defaults.drill_interval_days = {days} {e}",
                    path.display()
                ));
            }
        }
        // ADR-0012 2026-10-16 item 75 (#455): a collection's snapshot hook.
        for (i, lib) in self.collections.iter().enumerate() {
            for (key, value) in [
                ("snapshot_command", &lib.snapshot_command),
                ("release_command", &lib.release_command),
            ] {
                if value.as_deref().is_some_and(|c| c.trim().is_empty()) {
                    problems.push(format!(
                        "{}: collections[{i}] (\"{}\").{key} is empty (leave the key out \
                         for no command)",
                        path.display(),
                        lib.name
                    ));
                }
            }
            if lib.release_command.is_some() && lib.snapshot_command.is_none() {
                problems.push(format!(
                    "{}: collections[{i}] (\"{}\").release_command is set but \
                     snapshot_command is not: nothing takes a snapshot, so there is nothing \
                     to release",
                    path.display(),
                    lib.name
                ));
            }
        }
        for (i, as_cfg) in self.archive_sets.iter().enumerate() {
            if let Some(days) = as_cfg.verify_interval_days {
                if let Err(e) = validate_verify_interval_days(i64::from(days)) {
                    problems.push(format!(
                        "{}: archive_sets[{i}] (\"{}\").verify_interval_days = {days} {e}",
                        path.display(),
                        as_cfg.name
                    ));
                }
            }
        }
        // Issue #453: the copy and place floors. `min_copies` below 1 and
        // `min_locations` below 0 make the comparisons that enforce them
        // vacuous.
        if let Err(e) = validate_min_copies(i64::from(self.defaults.min_copies)) {
            problems.push(format!(
                "{}: defaults.min_copies = {} {e}",
                path.display(),
                self.defaults.min_copies
            ));
        }
        if let Err(e) = validate_min_locations(i64::from(self.defaults.min_locations)) {
            problems.push(format!(
                "{}: defaults.min_locations = {} {e}",
                path.display(),
                self.defaults.min_locations
            ));
        }
        for (i, as_cfg) in self.archive_sets.iter().enumerate() {
            if let Some(copies) = as_cfg.min_copies {
                if let Err(e) = validate_min_copies(i64::from(copies)) {
                    problems.push(format!(
                        "{}: archive_sets[{i}] (\"{}\").min_copies = {copies} {e}",
                        path.display(),
                        as_cfg.name
                    ));
                }
            }
        }
        // #493 (ADR-0012 items 149, 155): the per-location copy targets'
        // counts. Their names are checked against the catalog, not here.
        if let Err(e) = validate_copies_at(&self.defaults.copies_at) {
            problems.push(format!("{}: defaults.copies_at {e}", path.display()));
        }
        for (i, as_cfg) in self.archive_sets.iter().enumerate() {
            if let Some(map) = &as_cfg.copies_at {
                if let Err(e) = validate_copies_at(map) {
                    problems.push(format!(
                        "{}: archive_sets[{i}] (\"{}\").copies_at {e}",
                        path.display(),
                        as_cfg.name
                    ));
                }
            }
        }
        // Issue #421: a rise factor below 1 flags a falling rate, and NaN
        // flags nothing; both are switches, not thresholds.
        let factor = self.health().read_error_rise_factor;
        if !(factor.is_finite() && factor >= 1.0) {
            problems.push(format!(
                "{}: health.read_error_rise_factor = {factor} must be a number >= 1 (a cartridge \
                 is flagged when its corrected read errors per GiB rise by more than this \
                 factor between two verifies)",
                path.display()
            ));
        }
        // `[staging] jobs` (issue #368).
        let jobs = self.staging.jobs;
        if !(1..=crate::staging::jobs::MAX_JOBS).contains(&jobs) {
            problems.push(format!(
                "{}: staging.jobs = {jobs} must be between 1 and {} (how many units \
                 `stage create` and `collection run` stage at once)",
                path.display(),
                crate::staging::jobs::MAX_JOBS
            ));
        }
        // `[host_check]`: a load threshold of 0 or below would make every
        // host "loaded", and a pressure percentage outside (0, 100] is
        // either always or never true — each an off switch or an always-on
        // switch wearing a threshold's clothes, refused for the same reason
        // as `utilization_threshold` above.
        if let Some(hc) = &self.host_check {
            if !(hc.max_load_per_cpu.is_finite() && hc.max_load_per_cpu > 0.0) {
                problems.push(format!(
                    "{}: host_check.max_load_per_cpu = {} must be a number > 0 \
                     (the 1-minute load average per CPU above which the host is loaded)",
                    path.display(),
                    hc.max_load_per_cpu
                ));
            }
            for (key, value) in [
                ("max_memory_pressure_pct", hc.max_memory_pressure_pct),
                ("max_io_pressure_pct", hc.max_io_pressure_pct),
            ] {
                if !(value > 0.0 && value <= 100.0) {
                    problems.push(format!(
                        "{}: host_check.{key} = {value} must be > 0 and <= 100 \
                         (a percentage of the last minute spent fully stalled)",
                        path.display()
                    ));
                }
            }
        }
        problems
    }

    fn validate_ranges(&self, path: &Path) -> Result<()> {
        match self.range_problems(path).into_iter().next() {
            None => Ok(()),
            Some(msg) => Err(TapectlError::Config(msg)),
        }
    }

    /// The single definition (issue #96, and issue #272 by name) of what
    /// makes two `[[backends.lto]]` entries ambiguous: whatever makes
    /// `resolve_lto_backend` (STRICT, ADR-0010) and `resolve_device`
    /// (lenient) silently pick "whichever happened to be first" (issue
    /// #222) — both resolvers are `.find(...)`, so a hand-edited config
    /// that never went through `cli::backend::add` (which already refuses
    /// this exact shape, `src/cli/backend.rs`) loaded, and passed `config
    /// check`, cleanly. Compared pairwise: `name` by string equality (how
    /// every lookup by name works), `device_tape` via [`device_matches`]
    /// (string-equality-then-canonicalize — the same comparison
    /// `resolve_lto_backend`, `resolve_device` and `backend::add` already
    /// use), so a `/dev/nstN` target and a by-id symlink to it are caught
    /// as the same drive, not just a literal string match.
    ///
    /// Deliberately path-free: this is the ONLY thing [`backend_problems`]
    /// (which prefixes each message with the config's source path, for
    /// `Config::load` and `config check`) and [`resolve_lto_backend`]
    /// (issue #272 — which has no path, because `Config` does not retain
    /// where it was loaded from, and must refuse an ambiguous set
    /// regardless of which loader produced the `Config` it was handed)
    /// share. A second, hand-written pairwise comparison in either caller
    /// is exactly the drift issue #96 exists to prevent — extend the loop
    /// here, never add another one.
    fn backend_ambiguity_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let backends = &self.backends.lto;
        for i in 0..backends.len() {
            for j in (i + 1)..backends.len() {
                if backends[i].name == backends[j].name {
                    problems.push(format!(
                        "backends.lto[{i}] and backends.lto[{j}] share name \"{}\" — \
                         names must be unique, or lookups by name resolve to whichever \
                         entry happens to be first",
                        backends[i].name
                    ));
                }
                if device_matches(&backends[i].device_tape, &backends[j].device_tape) {
                    problems.push(format!(
                        "backends.lto[{i}] (\"{}\") and backends.lto[{j}] (\"{}\") both \
                         resolve to device_tape \"{}\" — two backends on the same drive make \
                         --device resolution ambiguous (resolve_lto_backend/resolve_device \
                         would silently pick the first); edit one block or point it at a \
                         different device",
                        backends[i].name, backends[j].name, backends[i].device_tape
                    ));
                }
            }
        }
        problems
    }

    /// [`backend_ambiguity_problems`] with each message prefixed by the
    /// config's source path, for callers that have one (`Config::load`,
    /// `config check`) — see that function's doc for why the ambiguity
    /// rule itself lives there and not here.
    fn backend_problems(&self, path: &Path) -> Vec<String> {
        self.backend_ambiguity_problems()
            .into_iter()
            .map(|msg| format!("{}: {msg}", path.display()))
            .collect()
    }

    fn validate_backends(&self, path: &Path) -> Result<()> {
        match self.backend_problems(path).into_iter().next() {
            None => Ok(()),
            Some(msg) => Err(TapectlError::Config(msg)),
        }
    }

    /// Every semantic problem `Config::load` would reject on an otherwise
    /// structurally-parseable config — [`Config::paths_problems`] then
    /// [`Config::size_problems`] then
    /// [`Config::closed_set_problems`] then [`Config::range_problems`] then
    /// [`Config::backend_problems`], in the same relative order
    /// `Config::load` checks them in, so the FIRST entry here is always
    /// identical to the error `Config::load` itself would raise.
    ///
    /// This is the shared source issue #173's lenient `config check` path
    /// (`policy::lenient_config`) reads for "is this value legal" — it must
    /// never grow a second opinion of its own on that question.
    pub(crate) fn semantic_problems(&self, path: &Path) -> Vec<String> {
        let mut problems = self.paths_problems(path);
        problems.extend(self.size_problems(path));
        problems.extend(self.closed_set_problems(path));
        problems.extend(self.range_problems(path));
        problems.extend(self.backend_problems(path));
        problems
    }

    /// The `[host_check]` settings in force: the table as written, or every
    /// default when the file has none.
    pub fn host_check(&self) -> HostCheckConfig {
        self.host_check.clone().unwrap_or_default()
    }

    /// The `[health]` settings in force: the table as written, or every
    /// default when the file has none (issue #421).
    pub fn health(&self) -> HealthConfig {
        self.health.clone().unwrap_or_default()
    }

    /// Write config to file.
    pub fn save(&self, path: &Path) -> Result<()> {
        let content =
            toml::to_string_pretty(self).map_err(|e| TapectlError::Config(e.to_string()))?;
        // 2.6.0 T1.4: a folder that cannot be made or written is named. A
        // file already there is written in place, so it keeps its own owner,
        // group and mode, and what is wrong with it is its own error.
        let folder = folder_of(path);
        let refused = |e: std::io::Error| LayoutRefusal::ConfigFolderNotWritable {
            config_file: path.to_path_buf(),
            folder: folder.clone(),
            why: e.to_string(),
        };
        std::fs::create_dir_all(&folder).map_err(refused)?;
        let new = !path.exists();
        std::fs::write(path, content).map_err(|e| {
            if new && !path.exists() {
                TapectlError::from(refused(e))
            } else {
                TapectlError::from(e)
            }
        })
    }
}

/// The `[[backends.lto]]` block a user must add before anything can touch tape,
/// as commented-out TOML.
///
/// Serde cannot emit this: an empty `Vec<LtoBackendConfig>` serializes to
/// nothing at all, so a fresh config.toml gives no hint that the section exists
/// or what it must contain. `init` appends this after serialization (TOML
/// round-trips drop comments, so it cannot live in the struct), and
/// [`no_lto_backend_error`] points at it.
pub const LTO_BACKEND_EXAMPLE: &str = r#"
# ---------------------------------------------------------------------------
# Tape drive. Uncomment and edit before `volume write` / `collection run`.
# Find your drive:  ls -l /dev/tape/by-id/
#
# Prefer the by-id paths: /dev/nstN numbering is not stable across reboots.
# ---------------------------------------------------------------------------
# [[backends.lto]]
# name = "lto6"
# device_tape = "/dev/tape/by-id/scsi-XXXXXXXX-nst"
# generation = "LTO-6"
# device_sg = "/dev/sg1"   # optional: derived from device_tape when absent
# Optional: the room past the drive's early warning, as scripts/lto-profile.sh measures it.
# post_warning_bytes = "99008M"   # measured, never guessed; without it no plan passes the fill ceiling
"#;

/// Error for "tape was asked for, but no drive is configured".
///
/// Shared by every site that resolves a tape backend so they cannot drift.
/// The bare string this replaced ("no LTO backend configured") stated a fact
/// and left the user to guess the file, the section name and its fields —
/// which is most of `init`'s first-run cliff (#124). It names the command
/// that adds a drive and the config file in use (ADR-0012 item 214):
/// `config_file` is the config's [`Config::source_file`], absent only for a
/// config built in memory, when the documented default stands in for it.
pub fn no_lto_backend_error(config_file: Option<&Path>) -> TapectlError {
    TapectlError::Config(format!(
        "no LTO drive configured — tapectl does not know what tape drive to use. Add it \
         with `tapectl drive add --name lto6 --device-tape /dev/tape/by-id/<drive>-nst` \
         (`ls -l /dev/tape/by-id/` lists the drives; the generation is read from its \
         model), which writes its [[backends.lto]] table to {}; the commented example \
         `tapectl init` left \
         there is the same table by hand",
        config_file_named(config_file)
    ))
}

/// `config_file` for a message, or the documented default when a config
/// built in memory has none. Honest about the uncertainty: home resolution
/// also honours --home and TAPECTL_HOME, which are not reachable from here.
fn config_file_named(config_file: Option<&Path>) -> String {
    config_file.map_or_else(
        || "your tapectl config (by default ~/.tapectl/config.toml)".to_string(),
        |p| p.display().to_string(),
    )
}

/// Membership check shared by every ADR-0012 boundary validator (issue
/// #171): compression, checksum mode, and each `--status` filter across the
/// CLI (`cli::cartridge`, `cli::unit`, `cli::stage`, `cli::snapshot`,
/// `cli::volume`). Returns the bare message, never a [`TapectlError`],
/// because each caller needs a different variant and a different amount of
/// context (`Config::load` names the file; the CLI commands do not).
pub fn validate_closed_set(
    field: &str,
    value: &str,
    accepted: &[&str],
) -> std::result::Result<(), String> {
    if accepted.contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "invalid {field} {value:?}: accepted values are {}",
            accepted.join(", ")
        ))
    }
}

/// #562: a `slice_size` is a positive multiple of 512 bytes wherever it is
/// set, so that a slice's cut is whole tar blocks (`volume-format-v3.md`
/// §3.3). The problem, or `None`.
pub fn slice_size_block_problem(bytes: i64) -> Option<String> {
    if bytes > 0 && bytes % 512 == 0 {
        return None;
    }
    Some(format!(
        "{bytes} bytes is not a positive multiple of 512: a slice holds whole tar blocks \
         (volume-format-v3.md §3.3); use a multiple of 512 bytes, such as 1G"
    ))
}

/// Item 287: a `compression_level` beside `compression`, in the algorithm's
/// own range. `compression_level = …` and why, or `None`. A level beside
/// `none`, or beside an algorithm Layout 3 does not carry (refused where
/// the algorithm is), is not judged here.
pub fn level_problem(compression: &str, level: Option<i64>) -> Option<String> {
    let level = level?;
    if !matches!(compression, "gzip" | "xz" | "zstd") {
        return None;
    }
    crate::staging::pack_level_problem(compression, level)
}

/// The compression values: `none` and the three algorithms tapectl carries
/// and compresses in-process (ADR-0012 items 285, 286; D11). One check for
/// `[defaults].compression` and an `[[archive_sets]]` entry's `compression`
/// (issue #171); there is no capability probe, because no host tool is asked.
pub const VALID_COMPRESSION_VALUES: &[&str] = &["none", "gzip", "xz", "zstd"];

pub fn validate_compression(value: &str) -> std::result::Result<(), String> {
    validate_closed_set("compression", value, VALID_COMPRESSION_VALUES)
}

/// Checksum modes `units.checksum_mode` accepts — the CHECK constraint in
/// `src/db/migrations/001_initial.sql`. ADR-0012 gives checksum mode "the
/// same treatment" as compression (issue #171): a bogus value must fail at
/// config load / archive-set write, not as an opaque SQLite CHECK-
/// constraint failure when a unit is finally written with it.
pub const VALID_CHECKSUM_MODES: &[&str] = &["mtime_size", "sha256", "sha256_on_archive"];

pub fn validate_checksum_mode(value: &str) -> std::result::Result<(), String> {
    validate_closed_set("checksum_mode", value, VALID_CHECKSUM_MODES)
}

/// A `verify_interval_days` (issue #422): at least one day. `audit`'s
/// `verify_age` reads 0 or below as "always overdue", and the readback age
/// gate (ADR-0012 2026-10-07 item 1) never continues an interrupted
/// readback under it, so such a value is an off switch wearing an
/// interval's clothes. The error is the reason only; each caller names the
/// key the way its input spells it (`[[archive_sets]]`'s or `[defaults]`'s
/// `verify_interval_days`, or `--verify-interval-days`) and the value.
///
/// `[defaults] verify_interval_days` (issue #453) is held to the same bound
/// at config load, `config check` and `config set`.
///
/// Only new values are refused — `archive-set create`/`edit`/`sync` and
/// config load. A catalog row already holding one keeps working: nothing
/// re-validates a stored row, and the gate reads every value totally.
pub fn validate_verify_interval_days(days: i64) -> std::result::Result<(), String> {
    if days >= 1 {
        Ok(())
    } else {
        Err(
            "must be >= 1 (how many days a copy may go without a passing full \
             `volume verify` before `audit` calls it overdue, and the oldest an \
             interrupted full readback may be and still be continued; at 0 or below \
             every copy is always overdue and no readback is ever continued)"
                .to_string(),
        )
    }
}

/// A `min_copies` (issue #453): at least one. The copy requirement is
/// compared as `copies < min_copies`, so 0 or below is satisfied by a unit
/// with no copy at all: `audit`'s `copy_count` goes vacuous, the staging
/// release (#440) frees a unit's slices at once, and the retire family loses
/// the below-policy fact it asks consent for (ADR-0008 Tier 2). The error is
/// the reason only; each caller names the key (`[defaults]`'s or
/// `[[archive_sets]]`'s `min_copies`, or `--min-copies`) and the value.
///
/// Like [`validate_verify_interval_days`], only new values are refused:
/// config load, `config check`/`set`, and `archive-set create`/`edit`/`sync`.
/// A catalog row already holding one keeps working.
pub fn validate_min_copies(copies: i64) -> std::result::Result<(), String> {
    if copies >= 1 {
        Ok(())
    } else {
        Err(
            "must be >= 1 (how many Copies each Version of a unit needs; at 0 or below a \
             unit with no copy at all meets it, so `audit`'s copy_count goes silent, \
             staging is released at once, and the retire family finds nothing below policy)"
                .to_string(),
        )
    }
}

/// A `[defaults] min_locations` (issue #453): zero or more. 0 is a real
/// choice (no distinct-place floor); below it the comparison is vacuous in
/// a way no operator meant. The error is the reason only; the caller names
/// the key and the value.
pub fn validate_min_locations(locations: i64) -> std::result::Result<(), String> {
    if locations >= 0 {
        Ok(())
    } else {
        Err(
            "must be >= 0 (how many distinct locations a tape-only unit's copies must span; \
             0 asks for no spread, and a negative count means nothing)"
                .to_string(),
        )
    }
}

/// A `copies_at` map (#493, ADR-0012 items 149 and 155), at any layer: each
/// key names a location, each value how many copies a unit should hold
/// there. A count is a whole number, 0 or more: 0 is a real choice (no copy
/// required there, the same as leaving the name out), and a negative count
/// means nothing. A name must not be blank. Whether each name is a
/// registered location is a catalog question, answered when a unit's policy
/// is resolved (`policy::resolve`) and by `archive-set create`/`edit`/`sync`.
/// The error is the reason only; each caller names the layer and the key.
pub fn validate_copies_at(map: &BTreeMap<String, i64>) -> std::result::Result<(), String> {
    if map.keys().any(|name| name.trim().is_empty()) {
        return Err("names a blank location; each key must be a location name".to_string());
    }
    if let Some((name, count)) = map.iter().find(|(_, count)| **count < 0) {
        return Err(format!(
            "\"{name}\" = {count} must be >= 0 (how many copies a unit should hold at that \
             location; 0 asks for none there, and a negative count means nothing)"
        ));
    }
    Ok(())
}

/// Match a configured `device_tape` against a requested device path.
///
/// String equality first (the common case, and the only comparison that
/// works for paths that don't exist — every microcosm test fixture uses
/// `/dev/null` or a nonexistent placeholder for both); falling back to
/// `std::fs::canonicalize` of both sides so a by-id symlink and the
/// `/dev/nstN` it resolves to are recognised as the same drive.
/// Canonicalize errors (either side missing) are treated as "no match", not
/// propagated — this is a best-effort convenience, not a filesystem check.
///
/// `pub(crate)` so `cli::backend::add` (issue #174) can reuse the exact same
/// comparison for its device-uniqueness check rather than reimplementing the
/// canonicalize-with-string-fallback dance a second time.
pub(crate) fn device_matches(configured: &str, requested: &str) -> bool {
    if configured == requested {
        return true;
    }
    match (
        std::fs::canonicalize(configured),
        std::fs::canonicalize(requested),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Resolve the configured LTO backend for a WRITE path (`volume init`,
/// `write`, `resume`) — STRICT (ADR-0010):
/// an explicit `device` that matches no configured `device_tape` is an
/// error, never a silent fallback to "whichever backend happened to be
/// first", which is the exact shape of issue #141.
///
/// - `device` given: the backend whose `device_tape` matches (string or
///   canonicalized path); no match is an error naming every configured
///   `device_tape` so the operator can see what does exist.
/// - `device` absent: the sole configured backend; zero is
///   [`no_lto_backend_error`]; more than one is an error naming every
///   backend and asking for `--device`.
///
/// Issue #272: refuses an ambiguous `[[backends.lto]]` set
/// ([`Config::backend_ambiguity_problems`]) FIRST, before either branch
/// above runs — with two entries colliding on the same drive, an explicit
/// `--device` does not disambiguate them either, both still match and
/// `.find` would still silently return whichever is first. Before this,
/// that guarantee rested entirely on `main.rs`'s dispatch never routing a
/// write command through `Config::load_tolerating_backend_ambiguity`
/// (issue #261's lenient loader for the named read/repair set); this
/// makes it hold regardless of which loader produced the `Config` this
/// function was handed, so a later write-resolving command added under
/// that lenient set inherits the refusal structurally rather than by
/// `main.rs` staying correct. `Config::load` still refuses this same
/// config at load time (unchanged) — this is a second, independent gate,
/// not a replacement for that one.
pub fn resolve_lto_backend<'a>(
    config: &'a Config,
    device: Option<&str>,
) -> Result<&'a LtoBackendConfig> {
    if let Some(msg) = config.backend_ambiguity_problems().into_iter().next() {
        return Err(TapectlError::Config(format!(
            "refusing to resolve an LTO drive for a write: {msg} (this config was \
             loaded via a path that tolerates the collision for read-only use; run \
             `tapectl config check` and fix it before writing)"
        )));
    }
    let backend = resolve_lto_backend_unchecked(config, device)?;
    // Review 17 U1: with no `device_sg` line (what `setup` writes) the sg
    // node is derived from the tape node, so a drive that is switched off
    // has neither. That is "no drive answers", not a configuration error
    // whose remedy is to write a `/dev/sgN` number into the config. One
    // `stat`, asked only in this case, where the refusal always was: a
    // backend that names its sg node resolves from the config alone, and a
    // drive that is off is then refused at the command's first touch of it.
    if backend.device_sg.is_empty() {
        crate::tape::drive_identity::drive_answers(&backend.device_tape)?;
    }
    // Issue #329: a write binds and sizes the cartridge from the chip read
    // through `device_sg`, so a PROVEN mismatch with the drive `device_tape`
    // names is refused here, before any MAM read or drive contact.
    if let Some(problem) = crate::tape::drive_identity::sg_pairing_problem(backend) {
        return Err(TapectlError::Config(format!(
            "refusing to resolve an LTO drive for a write: {problem}"
        )));
    }
    Ok(backend)
}

/// [`resolve_lto_backend`] before its device-pairing check.
fn resolve_lto_backend_unchecked<'a>(
    config: &'a Config,
    device: Option<&str>,
) -> Result<&'a LtoBackendConfig> {
    if let Some(dev) = device {
        return config
            .backends
            .lto
            .iter()
            .find(|b| device_matches(&b.device_tape, dev))
            .ok_or_else(|| {
                // ADR-0012 item 365 (Q23, review 15 UX1-2): each drive as
                // `name = path`, and a drive's name given here said to be
                // one. Names are not accepted (yet): the path is.
                let configured: Vec<String> = config
                    .backends
                    .lto
                    .iter()
                    .map(|b| format!("{} = {}", b.name, b.device_tape))
                    .collect();
                let named = config
                    .backends
                    .lto
                    .iter()
                    .find(|b| b.name == dev)
                    .map(|b| {
                        format!(
                            ". \"{dev}\" is a drive's name; --device takes its tape device \
                             path: --device {}",
                            b.device_tape
                        )
                    })
                    .unwrap_or_default();
                TapectlError::Config(format!(
                    "no [[backends.lto]] entry has device_tape = {dev} (configured: {}){named}",
                    if configured.is_empty() {
                        "none".to_string()
                    } else {
                        configured.join(", ")
                    }
                ))
            });
    }
    match config.backends.lto.len() {
        0 => Err(no_lto_backend_error(config.source_file.as_deref())),
        1 => Ok(&config.backends.lto[0]),
        _ => Err(several_drives_refusal(config)),
    }
}

/// The refusal when several drives are configured and no `--device` was
/// given: each drive's name with its tape device path, since `--device`
/// takes the path (review 15 UX1-2; a name is matched by nothing there).
fn several_drives_refusal(config: &Config) -> TapectlError {
    let drives: Vec<String> = config
        .backends
        .lto
        .iter()
        .map(|b| format!("{} = {}", b.name, b.device_tape))
        .collect();
    TapectlError::Config(format!(
        "multiple LTO drives configured ({}); pass --device to select one: it takes the drive's \
         tape device path, not its name",
        drives.join(", ")
    ))
}

/// The name of the drive [`planning_config`] stands in when none is
/// configured: never a drive's name, since a drive is named by `drive add`.
pub const PLANNING_STAND_IN: &str = "(no drive: --generation)";

/// `config` as a PLAN reads it (`volume plan`, `collection plan`; ADR-0012
/// item 214: planning needs no drive). Unchanged when a drive is configured
/// or `device` names one. With none configured and `generation` given
/// (`--generation`), a stand-in drive of that generation is added, with the
/// defaults a drive's table takes when it leaves them out (the 97% fill
/// ceiling, the 50M end-of-tape reserve, no `capacity_override`, no
/// `post_warning_bytes`): a generation is all a plan needs of a drive.
/// Apply `--fill-ceiling` after this ([`Config::with_fill_ceiling`]) so the
/// flag reaches the stand-in too. Never hand the result to anything but a
/// plan: the stand-in has no device.
pub fn planning_config(config: &Config, generation: Option<&str>, device: Option<&str>) -> Config {
    let mut planning = config.clone();
    if let (Some(generation), None, true) = (generation, device, config.backends.lto.is_empty()) {
        planning.backends.lto.push(LtoBackendConfig {
            name: PLANNING_STAND_IN.to_string(),
            device_tape: String::new(),
            device_sg: String::new(),
            generation: generation.to_string(),
            capacity_override: None,
            fill_ceiling: DEFAULT_FILL_CEILING,
            enospc_buffer: default_enospc_buffer(),
            post_warning_bytes: None,
        });
    }
    planning
}

/// Resolve the drive a PLAN sizes against (`volume plan`, `collection
/// plan`; ADR-0012 item 214) from the configuration alone. A plan writes
/// nothing and its drive need not be attached, so unlike
/// [`resolve_lto_backend`] this asks nothing of the device: no sg pairing
/// (no sysfs read), no chip, nothing opened, and a `device_tape` that does
/// not exist resolves by its name. Two `[[backends.lto]]` entries naming one
/// drive are not refused either: a plan is an estimate, and `config check`
/// names the collision. `device` picks a configured drive as a write's does
/// ([`device_matches`]); without it, the only one. No drive at all is an
/// error naming `--generation` and `drive add`; give `config` through
/// [`planning_config`] so that `--generation` stands in for one.
pub fn resolve_planning_backend<'a>(
    config: &'a Config,
    device: Option<&str>,
) -> Result<&'a LtoBackendConfig> {
    if device.is_none() && config.backends.lto.is_empty() {
        return Err(TapectlError::Config(format!(
            "no drive is configured in {} to plan against: plan for a generation with \
             --generation (LTO-6, say), or add the drive with `tapectl drive add --name lto6 \
             --device-tape /dev/tape/by-id/<drive>-nst`",
            config_file_named(config.source_file.as_deref())
        )));
    }
    resolve_lto_backend_unchecked(config, device)
}

/// Resolve a device path (and, if known, its backend) for a READ path
/// (`volume identify`, `verify`, `read-slices`, `catalog rebuild`,
/// `restore`) — LENIENT (ADR-0010): these must stay usable on a rebuilt
/// machine that has keys and no `drive add` yet (ADR-0005's DR path), so
/// an explicit `device` is used exactly as given and the backend is
/// whatever matches it, or `None` — this function never errors when
/// `device` is `Some`.
///
/// - `device` given: returned as-is, paired with whatever backend matches it
///   (or `None`).
/// - `device` absent: the sole configured backend's `device_tape`; zero
///   backends is an error (there is truly nothing to read from); more than
///   one is an error asking for `--device`, mirroring
///   [`resolve_lto_backend`].
pub fn resolve_device<'a>(
    config: &'a Config,
    device: Option<&str>,
) -> Result<(String, Option<&'a LtoBackendConfig>)> {
    let (dev, backend) = resolve_device_unchecked(config, device)?;
    // Issue #329, the lenient half: a read path never refuses over config
    // (DR must work), but a backend whose `device_sg` is PROVEN to be
    // another drive is not used for this contact's MAM read, log sweep or
    // drive attribution — it proceeds exactly as a no-backend (DR) read.
    let backend = match backend {
        Some(b) => match crate::tape::drive_identity::sg_pairing_problem(b) {
            // Review 17 U1: no sg node to derive because no tape node is
            // there is a drive that is off. A read that opens it says so in
            // one line at its first touch (`contact_runner::ReadCheck`),
            // and a warning here first, about a `device_sg` that is not
            // set, was the same fact said a worse way.
            Some(_)
                if b.device_sg.is_empty()
                    && crate::tape::drive_identity::node_absent(&b.device_tape).is_some() =>
            {
                None
            }
            Some(problem) => {
                tracing::warn!(
                    "{problem} Proceeding as if no backend matched: this read records no \
                     cartridge chip, log pages or drive."
                );
                None
            }
            None => Some(b),
        },
        None => None,
    };
    Ok((dev, backend))
}

/// [`resolve_device`] before its device-pairing check.
fn resolve_device_unchecked<'a>(
    config: &'a Config,
    device: Option<&str>,
) -> Result<(String, Option<&'a LtoBackendConfig>)> {
    if let Some(dev) = device {
        let backend = config
            .backends
            .lto
            .iter()
            .find(|b| device_matches(&b.device_tape, dev));
        return Ok((dev.to_string(), backend));
    }
    match config.backends.lto.len() {
        0 => Err(TapectlError::Config(format!(
            "no drive configured in {} and no --device given: name the drive with \
             --device /dev/tape/by-id/<drive>-nst, or add it with `tapectl drive add`",
            config_file_named(config.source_file.as_deref())
        ))),
        1 => {
            let b = &config.backends.lto[0];
            Ok((b.device_tape.clone(), Some(b)))
        }
        _ => Err(several_drives_refusal(config)),
    }
}

/// Resolved paths for one archive.
///
/// Two shapes (2.6.0, `docs/design/v2.6-install-plan.md` 3.1). A single
/// folder, [`TapectlPaths::new`]: everything is a child of `home`, as in
/// every release before. A config with a `[paths]` table,
/// [`TapectlPaths::with_layout`]: `home` is the state folder, and
/// `config_file` and `logs_dir` are the two fields that may be elsewhere.
/// Nothing else is built from a path by hand: a caller that wants the work
/// folder or the default staging folder asks here.
#[derive(Debug, Clone)]
pub struct TapectlPaths {
    /// The state folder: the catalog, `keys/`, `stage-reports/`, `locks/`
    /// and `tmp/` are its children. For a single-folder home it is the home.
    pub home: PathBuf,
    pub config_file: PathBuf,
    pub db_file: PathBuf,
    pub keys_dir: PathBuf,
    /// The per-stage-set text reports `stage create` writes (slice sizes
    /// and hashes). Not "receipts": that word means the recipient list a
    /// stage set was encrypted to (CONTEXT.md, issue #361).
    pub stage_reports_dir: PathBuf,
    pub logs_dir: PathBuf,
    /// `<state>/tmp`: the work folder. It holds plaintext file names (the
    /// write's catalog snapshot, the index files, a rebuild's decrypted
    /// envelope), so it stays on the catalog's device, beside the catalog
    /// (the 2026-10-06 ruling); `locks/` stays there too, found from the
    /// catalog's own path (`staging::lock`).
    pub work_dir: PathBuf,
    /// Whether `[paths]` put the state or the logs somewhere other than
    /// beside the config ([`Self::is_split`]).
    split: bool,
}

impl TapectlPaths {
    pub fn new(home: PathBuf) -> Self {
        Self {
            config_file: home.join("config.toml"),
            db_file: home.join("tapectl.db"),
            keys_dir: home.join("keys"),
            stage_reports_dir: home.join("stage-reports"),
            logs_dir: home.join("logs"),
            work_dir: home.join("tmp"),
            split: false,
            home,
        }
    }

    /// The paths of the archive whose config is `config_file`, placed by
    /// that file's `[paths]` table: the state folder is `layout.state`, or
    /// the config file's own folder when the key is absent; the logs are
    /// `layout.logs`, or `<state>/logs`. The catalog, the keys, the stage
    /// reports and the work folder are the state folder's children, as in
    /// [`TapectlPaths::new`]. An empty table next to a `config.toml` is
    /// therefore exactly `new(<its folder>)`.
    ///
    /// Nothing is checked or created here, and no path is made absolute:
    /// [`PathsConfig::validate`] has refused a relative value before this
    /// is called, and [`crate::startup`] says what a missing state folder
    /// means.
    pub fn with_layout(config_file: PathBuf, layout: &PathsConfig) -> Self {
        let state = layout
            .state
            .clone()
            .unwrap_or_else(|| folder_of(&config_file));
        let mut paths = Self::new(state);
        let beside = Self::new(folder_of(&config_file));
        paths.config_file = config_file;
        if let Some(logs) = &layout.logs {
            paths.logs_dir = logs.clone();
        }
        paths.split = paths.home != beside.home || paths.logs_dir != beside.logs_dir;
        paths
    }

    /// Whether this archive is in the split layout: its config's `[paths]`
    /// put the state folder or the logs somewhere else. False for a single
    /// folder, `--home DIR --config FILE` with no table in the file included:
    /// every message and mode of that shape is what it was before 2.6.0.
    pub fn is_split(&self) -> bool {
        self.split
    }

    /// The keys folder as a message names it: `keys` for a single folder,
    /// whose reader knows the home, and the whole path where the layout is
    /// split.
    pub fn keys_shown(&self) -> String {
        if self.split {
            self.keys_dir.display().to_string()
        } else {
            "keys".to_string()
        }
    }

    /// Refuse, by its typed refusal, a split layout's state folder that is
    /// not there or is not a folder. It is never made: an empty mount point
    /// would get a second archive (plan 3.3). `Ok` for a single folder.
    pub fn require_state_folder(&self) -> Result<()> {
        if !self.split {
            return Ok(());
        }
        let (config_file, state) = (self.config_file.clone(), self.home.clone());
        Err(match std::fs::metadata(&self.home) {
            Ok(m) if m.is_dir() => return Ok(()),
            Ok(_) => LayoutRefusal::StateNotAFolder { config_file, state }.into(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                LayoutRefusal::StateMissing { config_file, state }.into()
            }
            Err(e) => TapectlError::Other(format!(
                "the state folder {} cannot be reached: {e} (`[paths]` in {} names it). Run \
                 the command as the account the archive belongs to",
                state.display(),
                config_file.display()
            )),
        })
    }

    /// Whether the session logs are inside the state folder, which a split
    /// layout keeps closed to everyone: no `[ops] group` can reach them
    /// there.
    pub fn logs_in_state_folder(&self) -> bool {
        real_path(&self.logs_dir).starts_with(real_path(&self.home))
    }

    /// Whether the state folder is the folder that holds the config.
    fn state_holds_the_config(&self) -> bool {
        real_path(&self.home) == real_path(&folder_of(&self.config_file))
    }

    /// Where staging goes when the config does not say: `<state>/staging`.
    /// The one place that joins the name (R3 2.4 counted four).
    pub fn default_staging_dir(&self) -> PathBuf {
        self.home.join("staging")
    }

    /// Create all directories if they don't exist, and tighten every one
    /// (freshly created or pre-existing) to 0700.
    ///
    /// Issue #41: `~/.tapectl` holds the plaintext content-metadata index
    /// (`tapectl.db`, stage reports, file tables) the on-tape format works hard
    /// to keep out of plaintext — leaving the directory tree at whatever
    /// the process umask hands out (0755 on a stock single-user box)
    /// contradicts that. Tightening runs every call, not just on first
    /// creation, so an already-initialized `~/.tapectl` gets the same
    /// treatment as a fresh `init` — this is idempotent and, via
    /// `secure_path`, never fails the caller: a directory this process
    /// does not own (e.g. a shared multi-user box) only logs a warning
    /// rather than aborting an otherwise-fine command.
    pub fn ensure_dirs(&self) -> Result<()> {
        self.ensure_dirs_shared(None)
    }

    /// [`Self::ensure_dirs`], with the session logs shared with `ops_group`
    /// when one is configured (`[ops] group`, issue #393): the home 0710 and
    /// `logs/` 2750, both given that group, and every other entry of the
    /// home closed to group and others ([`Self::close_home_to_group`]: the
    /// home's execute bit would otherwise let a member open any of them by
    /// name). Every other directory stays 0700. `None` is the private home, and undoes a
    /// shared one: an `[ops]` table removed from config.toml takes the
    /// group's access away on the next command.
    ///
    /// A group that does not exist, or one the service user is not a member
    /// of (`chgrp` needs that), is a warning, like every chmod here, never a
    /// failure: `config check` names it. Either way the directory it could
    /// not give the group stays 0700 — fail closed, never open to the group
    /// it happened to have.
    ///
    /// A split layout ([`Self::is_split`]) has its logs elsewhere, so its
    /// state folder is 0700 whatever the group, and so are its children;
    /// only the logs folder is shared ([`Self::ensure_split_dirs`]).
    pub fn ensure_dirs_shared(&self, ops_group: Option<&str>) -> Result<()> {
        let gid = ops_group.and_then(|name| {
            let found = nix::unistd::Group::from_name(name).ok().flatten();
            if found.is_none() {
                tracing::warn!(
                    group = name,
                    "[ops] group does not exist; the session logs stay private"
                );
            }
            found.map(|g| g.gid)
        });
        if self.split {
            return self.ensure_split_dirs(gid);
        }
        // `locks/` and `tmp/` are made here too, at 0700, not first by the
        // code that uses them (issue #393): made there, they are born at the
        // umask's mode, and inside a home the `[ops]` group can traverse a
        // member could open a lockfile and `flock` it — stalling a writer —
        // until the next command's sweep closed them.
        let locks_dir = self.home.join("locks");
        for dir in [
            &self.home,
            &self.keys_dir,
            &self.stage_reports_dir,
            &self.logs_dir,
            &locks_dir,
            &self.work_dir,
        ] {
            std::fs::create_dir_all(dir)?;
            let mut mode = match gid {
                Some(_) if dir == &self.home => 0o710,
                Some(_) if dir == &self.logs_dir => 0o2750,
                _ => 0o700,
            };
            if let Some(gid) = gid {
                if mode != 0o700 && !given_to_group(dir, gid) {
                    mode = 0o700;
                }
            }
            secure_path(dir, mode);
        }
        if gid.is_some() {
            self.close_home_to_group();
        }
        Ok(())
    }

    /// [`Self::ensure_dirs_shared`] for a split layout (plan 3.2, R3 risk 4):
    /// the state folder and its children at 0700, never 0710, since a member
    /// of the ops group has nothing to reach there; and, on its own, the logs
    /// folder, at 2750 with the group `gid` or 0700 without.
    ///
    /// The folder that holds the config is never touched, not even where it
    /// is the state folder too (`[paths]` with `logs` alone): it may hold
    /// files that are not the archive's, and the ops group reads the config
    /// there. The children of the state folder are closed all the same.
    ///
    /// The state folder is never made ([`Self::require_state_folder`]). A
    /// logs folder that is not there is made, its last component only, and
    /// one that cannot be is a warning: a command runs without a session log
    /// (`progress::start_session`), and it is not stopped for the lack of
    /// the folder.
    fn ensure_split_dirs(&self, gid: Option<nix::unistd::Gid>) -> Result<()> {
        self.require_state_folder()?;
        if !self.state_holds_the_config() {
            secure_path(&self.home, 0o700);
        }
        let locks_dir = self.home.join("locks");
        for dir in [
            &self.keys_dir,
            &self.stage_reports_dir,
            &locks_dir,
            &self.work_dir,
        ] {
            std::fs::create_dir_all(dir)?;
            secure_path(dir, 0o700);
        }
        if !self.logs_dir.is_dir() {
            use std::os::unix::fs::DirBuilderExt;
            let made = std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&self.logs_dir);
            if let Err(e) = made {
                tracing::warn!(
                    path = %self.logs_dir.display(),
                    error = %e,
                    "the logs folder is not there and cannot be made (is its filesystem \
                     mounted?); continuing without session logs"
                );
                return Ok(());
            }
        }
        if real_path(&self.logs_dir) == real_path(&folder_of(&self.config_file)) {
            return Ok(());
        }
        // Logs put on the state folder or inside it never open it.
        let mode = match gid {
            Some(gid) if !self.logs_in_state_folder() && given_to_group(&self.logs_dir, gid) => {
                0o2750
            }
            _ => 0o700,
        };
        secure_path(&self.logs_dir, mode);
        Ok(())
    }

    /// With the home traversable by the `[ops]` group (0710), any file in it
    /// whose name a member knows is theirs to open if its own mode lets
    /// them: `config.toml`, `tapectl.db` and its sidecars, `locks/` and its
    /// lockfiles (a member could `flock` one and stall a writer), `tmp/`
    /// (the write's plaintext `catalog.db`), a `staging/` made by hand.
    /// Under the private 0700 home their modes never mattered, and several
    /// are created with the umask's. So every direct child of the home but
    /// `logs/` loses its group and other bits here, whatever made it (issue
    /// #393: the group reads the logs and nothing else). A symlink is left
    /// alone: its target's own modes decide, home or no home. Like
    /// [`secure_path`], a chmod that fails is a warning, never a failure.
    fn close_home_to_group(&self) {
        use std::os::unix::fs::PermissionsExt;
        let Ok(entries) = std::fs::read_dir(&self.home) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path == self.logs_dir {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let mode = meta.permissions().mode() & 0o7777;
            if mode & 0o077 != 0 {
                secure_path(&path, mode & 0o7700);
            }
        }
    }

    /// Check if tapectl has been initialized (DB exists).
    pub fn is_initialized(&self) -> bool {
        self.db_file.exists()
    }
}

#[cfg(test)]
mod tests {
    //! Issue #41: `~/.tapectl` was created with no explicit mode anywhere,
    //! so it ends up whatever the process umask hands out — on a stock
    //! single-user box (umask 022) that's 0755 dirs / 0644 files, which
    //! leaves the plaintext content-metadata index (tapectl.db, stage reports,
    //! file tables) world-readable. These tests assert actual mode bits,
    //! never "does it not error", since that's exactly the class of test
    //! that would pass whether or not the fix is present.
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path)
            .unwrap_or_else(|e| panic!("metadata({}) failed: {e}", path.display()))
            .permissions()
            .mode()
            & 0o777
    }

    fn all_dirs(paths: &TapectlPaths) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("home", paths.home.clone()),
            ("keys_dir", paths.keys_dir.clone()),
            ("stage_reports_dir", paths.stage_reports_dir.clone()),
            ("logs_dir", paths.logs_dir.clone()),
            // Issue #393: made by the home's preparation, not first by the
            // code that uses them, so they are never born at the umask's
            // mode inside a group-traversable home.
            ("locks", paths.home.join("locks")),
            ("tmp", paths.home.join("tmp")),
        ]
    }

    #[test]
    fn ensure_dirs_creates_home_and_every_subdir_at_0700() {
        let tmp = TempDir::new().unwrap();
        // home itself is the "intermediate" relative to the four subdirs
        // (the "leaves") — this single assertion set covers both, per the
        // task's requirement to verify leaf AND intermediate.
        let home = tmp.path().join(".tapectl");
        let paths = TapectlPaths::new(home);
        paths.ensure_dirs().unwrap();

        for (name, dir) in all_dirs(&paths) {
            assert!(dir.is_dir(), "{name} should exist");
            assert_eq!(
                mode_of(&dir),
                0o700,
                "{name} ({}) should be 0700, was {:o}",
                dir.display(),
                mode_of(&dir)
            );
        }
    }

    /// Issue #393: with an `[ops] group`, the home is traversable (0710) and
    /// `logs/` readable (2750) by that group, both owned by it, and nothing
    /// else opens to it — every other directory stays 0700, and every other
    /// entry of the home, whatever made it, loses its group and other bits. Without the group (the table removed), the next
    /// command takes the access back. The group is this process's own
    /// primary one, the only group a test can be sure it may `chgrp` to.
    #[test]
    fn an_ops_group_shares_the_logs_and_nothing_else() {
        use std::os::unix::fs::MetadataExt;
        let tmp = TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
        paths.ensure_dirs().unwrap();
        std::fs::write(&paths.config_file, "").unwrap();
        std::fs::set_permissions(&paths.config_file, std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let gid = nix::unistd::getegid();
        let group = nix::unistd::Group::from_gid(gid).unwrap().unwrap().name;

        paths.ensure_dirs_shared(Some(&group)).unwrap();
        let full_mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(full_mode(&paths.home), 0o710);
        assert_eq!(
            full_mode(&paths.logs_dir),
            0o2750,
            "setgid: logs take the group"
        );
        assert_eq!(
            std::fs::metadata(&paths.logs_dir).unwrap().gid(),
            gid.as_raw()
        );
        for (name, dir) in all_dirs(&paths) {
            if dir != paths.home && dir != paths.logs_dir {
                assert_eq!(mode_of(&dir), 0o700, "{name} stays private");
            }
        }
        assert_eq!(mode_of(&paths.config_file), 0o600);

        // Everything else the home comes to hold, made by the code that
        // makes it and then given the umask's modes, as a 022 umask would:
        // the catalog, `locks/` and a lockfile, `tmp/`, and what an
        // operator leaves there. A member can open none of it by name.
        let _db = crate::db::open(&paths.db_file).unwrap();
        let _lock = crate::staging::lock::acquire(&paths.db_file, 1).unwrap();
        let _work = crate::staging::home_work_dir(&paths, "t").unwrap();
        let locks = paths.home.join("locks");
        let stray_dir = paths.home.join("staging");
        let stray_file = paths.home.join("notes.txt");
        std::fs::create_dir(&stray_dir).unwrap();
        std::fs::write(&stray_file, "x").unwrap();
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, "x").unwrap();
        std::os::unix::fs::symlink(&outside, paths.home.join("link")).unwrap();
        for (p, m) in [
            (&paths.db_file, 0o644),
            (&locks, 0o755),
            (&paths.home.join("tmp"), 0o755),
            (&stray_dir, 0o755),
            (&stray_file, 0o664),
            (&outside, 0o644),
        ] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        }
        paths.ensure_dirs_shared(Some(&group)).unwrap();
        let mut seen = 0;
        for entry in std::fs::read_dir(&paths.home).unwrap() {
            let p = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            if p == paths.logs_dir || meta.file_type().is_symlink() {
                continue;
            }
            seen += 1;
            assert_eq!(
                meta.permissions().mode() & 0o077,
                0,
                "{} is open to the group or others",
                p.display()
            );
        }
        assert!(
            seen >= 8,
            "positive control: the sweep saw the home's entries ({seen})"
        );
        assert_eq!(mode_of(&locks), 0o700, "the owner's bits are kept");
        assert_eq!(mode_of(&stray_file), 0o600);
        assert_eq!(
            mode_of(&outside),
            0o644,
            "a symlink's target is not ours to change"
        );

        // A group that does not exist shares nothing and fails nothing.
        paths
            .ensure_dirs_shared(Some("tapectl-no-such-group-393"))
            .unwrap();
        assert_eq!(mode_of(&paths.home), 0o700);

        paths.ensure_dirs_shared(Some(&group)).unwrap();
        paths.ensure_dirs().unwrap();
        assert_eq!(
            full_mode(&paths.home),
            0o700,
            "the table removed: private again"
        );
        assert_eq!(full_mode(&paths.logs_dir), 0o700);
    }

    /// Issue #393, failing closed: when the service user cannot give the
    /// directories the ops group (not a member: `chgrp` is EPERM), the home
    /// and `logs/` stay 0700 rather than opening to whatever group they
    /// already carry. `root` is a group this process may not `chgrp` to
    /// unless it is root or in it, in which case there is nothing to show.
    #[test]
    fn an_ops_group_that_cannot_be_given_shares_nothing() {
        let root = nix::unistd::Gid::from_raw(0);
        let in_root = nix::unistd::geteuid().is_root()
            || nix::unistd::getegid() == root
            || nix::unistd::getgroups().is_ok_and(|g| g.contains(&root));
        if in_root {
            eprintln!("skipping: this process may chgrp to root");
            return;
        }
        let tmp = TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
        paths.ensure_dirs().unwrap();
        let name = nix::unistd::Group::from_gid(root).unwrap().unwrap().name;

        paths.ensure_dirs_shared(Some(&name)).unwrap();
        let full_mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(full_mode(&paths.home), 0o700, "the home stays closed");
        assert_eq!(full_mode(&paths.logs_dir), 0o700, "logs/ stays closed");
    }

    #[test]
    fn ensure_dirs_is_idempotent_and_does_not_error() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join(".tapectl");
        let paths = TapectlPaths::new(home);

        paths.ensure_dirs().unwrap();
        // Second call must not error, and modes must remain 0700.
        paths.ensure_dirs().unwrap();

        for (name, dir) in all_dirs(&paths) {
            assert_eq!(mode_of(&dir), 0o700, "{name} should stay 0700 on re-run");
        }
    }

    /// Umask-independent mutation detector (advisor guidance): this box's
    /// umask (0002) happens to make a *freshly created* dir land at 0755,
    /// which already differs from 0700 — so the "fresh creation" test above
    /// would also catch a reverted fix here. But on a box with umask 077, a
    /// freshly created dir would coincidentally already be 0700 even with
    /// no chmod call at all, and that test would falsely "pass" against
    /// reverted code. Seeding an explicitly-loose pre-existing directory and
    /// asserting it gets *tightened* is independent of umask entirely: with
    /// the fix reverted, a pre-existing 0755 dir is left completely
    /// untouched (create_dir_all no-ops on a dir that already exists), so
    /// this test fails identically no matter what the ambient umask is.
    #[test]
    fn ensure_dirs_tightens_a_pre_existing_loose_directory() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join(".tapectl");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mode_of(&home), 0o755, "fixture must start loose");

        let paths = TapectlPaths::new(home.clone());
        paths.ensure_dirs().unwrap();

        assert_eq!(
            mode_of(&home),
            0o700,
            "a pre-existing 0755 home dir must be tightened to 0700"
        );
    }

    // --- stage-reports/ (issue #361) ----------------------------------------
    //
    // "Receipt" means the recipient list a stage set was encrypted to
    // (CONTEXT.md); the per-stage-set text files are stage reports, in
    // <home>/stage-reports/. A 1.x home's receipts/ is not moved (ADR-0012
    // item 258(d)).

    #[test]
    fn ensure_dirs_creates_stage_reports_not_receipts() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join(".tapectl");
        TapectlPaths::new(home.clone()).ensure_dirs().unwrap();
        assert!(home.join("stage-reports").is_dir());
        assert!(!home.join("receipts").exists());
    }

    #[test]
    fn secure_path_sets_directory_mode() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("loose");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        secure_path(&dir, 0o700);

        assert_eq!(mode_of(&dir), 0o700);
    }

    #[test]
    fn secure_path_sets_file_mode() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("loose.txt");
        std::fs::write(&file, b"content").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        secure_path(&file, 0o600);

        assert_eq!(mode_of(&file), 0o600);
    }

    #[test]
    fn secure_path_on_missing_path_does_not_panic_or_propagate() {
        let tmp = TempDir::new().unwrap();
        let ghost = tmp.path().join("does-not-exist");
        // Best-effort: must not panic. There is nothing to assert on the
        // filesystem afterward — the guarantee under test is "doesn't
        // crash the caller", which a successful return from this call
        // (never a Result, so nothing to unwrap) demonstrates directly.
        secure_path(&ghost, 0o700);
        assert!(!ghost.exists());
    }

    /// The commented `[[backends.lto]]` example `init` writes is the first
    /// thing a user edits, and the error message reprints it verbatim. If a
    /// field is renamed, made required, or dropped, the example silently
    /// becomes instructions that produce a config the tool then rejects.
    ///
    /// So: uncomment it exactly as a user would and require that it parses into
    /// a real backend.
    #[test]
    fn the_commented_lto_example_is_a_valid_backend_once_uncommented() {
        let uncommented: String = LTO_BACKEND_EXAMPLE
            .lines()
            .filter(|l| !l.trim_start().starts_with("# ---") && !l.trim().is_empty())
            .map(|l| l.trim_start().trim_start_matches('#').trim_start())
            .filter(|l| l.starts_with("[[") || l.contains(" = "))
            .collect::<Vec<_>>()
            .join("\n");

        let cfg: Config = toml::from_str(&uncommented).unwrap_or_else(|e| {
            panic!("uncommented example is not valid config: {e}\n{uncommented}")
        });

        assert_eq!(
            cfg.backends.lto.len(),
            1,
            "example should define exactly one backend, got:\n{uncommented}"
        );
        let b = &cfg.backends.lto[0];
        assert!(!b.name.is_empty());
        assert!(b.device_tape.starts_with("/dev/"));
        assert!(b.device_sg.starts_with("/dev/"));
        // ADR-0012 item 214: the template carries post_warning_bytes, and
        // it reads as the measured room it is (decimal, home2's spelling).
        assert_eq!(
            b.post_warning_room_bytes().unwrap(),
            Some(99_008_000_000),
            "{uncommented}"
        );
        assert!(
            LTO_BACKEND_EXAMPLE.contains("scripts/lto-profile.sh"),
            "the line says what measures it"
        );
        // ADR-0010: the example declares a generation, not a capacity — it
        // must survive the same parser `config check`/`Config::load` uses.
        assert!(
            crate::media::Generation::parse(&b.generation).is_some(),
            "example generation {:?} must parse",
            b.generation
        );
    }

    /// As shipped (fully commented) the example must be inert: appending it to
    /// a freshly serialized config must still parse, and must NOT declare a
    /// backend — otherwise `init` would hand every new user a half-configured
    /// drive pointing at a placeholder device path.
    #[test]
    fn the_example_is_inert_until_the_user_uncomments_it() {
        let mut text = toml::to_string_pretty(&Config::default()).unwrap();
        text.push_str(LTO_BACKEND_EXAMPLE);
        let cfg: Config = toml::from_str(&text).expect("config + example must parse");
        assert!(
            cfg.backends.lto.is_empty(),
            "the shipped example must declare no backend"
        );
    }

    /// Issue #140: the default was `/mnt/staging`, which on a stock machine
    /// does not exist and where it does is root-owned — so `init` wrote a
    /// path that was never going to work and `config check` warned about it
    /// forever. The default must now be somewhere the user who ran `init`
    /// can actually write.
    #[test]
    fn the_default_staging_dir_lives_under_the_tapectl_home() {
        let dir = default_staging_dir();
        assert!(
            dir.starts_with(default_home().to_string_lossy().as_ref()),
            "staging default {dir} is not under the tapectl home"
        );
        assert!(dir.ends_with("staging"), "{dir}");
        assert_ne!(dir, "/mnt/staging");
    }

    // ---- issue #391: the fill ceiling ----

    const LTO_BLOCK: &str = "[[backends.lto]]\nname = \"d\"\ndevice_tape = \"/dev/null\"\n\
                             device_sg = \"/dev/null\"\ngeneration = \"LTO-6\"\n";

    // ---- ADR-0012 item 258(d): an old key is an unknown key ----
    //
    // 1.x refused these by name, with a remediation; 2.0 keeps no list of
    // them. Each is refused by the same `deny_unknown_fields` as a typo, and
    // none may ever load.

    /// `Config::load` of `body`, which must fail as an unknown field naming
    /// `key`.
    fn assert_refused_as_unknown(body: &str, key: &str) {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, body).unwrap();
        let msg = Config::load(&path)
            .expect_err(&format!("{body:?} must not load"))
            .to_string();
        assert!(msg.contains("unknown field"), "{body:?} -> {msg}");
        assert!(msg.contains(key), "{body:?} -> {msg}");
        assert!(
            !msg.contains("renamed") && !msg.contains("was removed"),
            "{msg}"
        );
    }

    /// `[[backends.lto]]`: ADR-0010's `media_type`/`nominal_capacity`, spec
    /// W4's `block_size`/`hardware_compression`, #391's
    /// `usable_capacity_factor`.
    #[test]
    fn the_old_backend_keys_are_refused_as_unknown() {
        for key in [
            "media_type = \"LTO-6\"",
            "nominal_capacity = \"2.5TB\"",
            "block_size = \"512K\"",
            "hardware_compression = false",
            "usable_capacity_factor = 0.92",
        ] {
            let name = key.split(' ').next().unwrap();
            assert_refused_as_unknown(&format!("{LTO_BLOCK}{key}\n"), name);
        }
    }

    /// `[packing]` is gone (#172): `min_free_for_append`, `strategy` and
    /// `fill_threshold` were its only members.
    #[test]
    fn the_packing_table_is_refused_as_unknown() {
        assert_refused_as_unknown("[packing]\nmin_free_for_append = \"50G\"\n", "packing");
        assert_refused_as_unknown(
            "[packing]\nstrategy = \"best_fit_decreasing\"\nfill_threshold = 0.95\n",
            "packing",
        );
    }

    /// `[labels]` is gone (#172): `format` was its only member.
    #[test]
    fn the_labels_table_is_refused_as_unknown() {
        assert_refused_as_unknown("[labels]\nformat = \"L{gen}-{seq:04}\"\n", "labels");
    }

    /// `[defaults]`: #348's `min_copies_for_tape_only` and
    /// `min_locations_for_tape_only`, #172's `hash`.
    #[test]
    fn the_old_defaults_keys_are_refused_as_unknown() {
        for (body, key) in [
            (
                "[defaults]\nmin_copies_for_tape_only = 3\n",
                "min_copies_for_tape_only",
            ),
            (
                "[defaults]\nmin_locations_for_tape_only = 1\n",
                "min_locations_for_tape_only",
            ),
            ("[defaults]\nhash = \"sha256\"\n", "hash"),
        ] {
            assert_refused_as_unknown(body, key);
        }
    }

    /// `[dar]` is gone with dar (D11, item 241): the table is an unknown key,
    /// named in the refusal; `[tar]` is the one that takes a binary.
    #[test]
    fn the_dar_table_is_refused_as_unknown() {
        assert_refused_as_unknown("[dar]\nbinary = \"dar\"\n", "dar");
        assert_refused_as_unknown("[dar]\nbinary = \"/usr/bin/dar\"\n", "dar");
        assert!(load_text("[tar]\nbinary = \"tar\"\n").is_ok());
    }

    /// `preserve_fsa` is gone (D11, item 253): refused by name in
    /// `[defaults]` and in an `[[archive_sets]]` table, as any unknown key is.
    /// `[staging] hash_threads` went earlier (D11) and stays refused.
    #[test]
    fn preserve_fsa_and_hash_threads_are_refused_as_unknown() {
        assert_refused_as_unknown("[defaults]\npreserve_fsa = true\n", "preserve_fsa");
        assert_refused_as_unknown(
            "[[archive_sets]]\nname = \"a\"\npreserve_fsa = false\n",
            "preserve_fsa",
        );
        assert_refused_as_unknown("[staging]\nhash_threads = 2\n", "hash_threads");
    }

    /// `compression` takes `none` and the three algorithms tapectl carries,
    /// and nothing else (items 285, 286): the values dar alone could take are
    /// refused at load, with no probe of any host tool.
    #[test]
    fn compression_takes_only_the_carried_algorithms() {
        for ok in ["none", "gzip", "xz", "zstd"] {
            let text = format!("[defaults]\ncompression = \"{ok}\"\n");
            assert!(load_text(&text).is_ok(), "{ok}");
        }
        for bad in ["bzip2", "lzo", "lzma", "lz4"] {
            let text = format!("[defaults]\ncompression = \"{bad}\"\n");
            let msg = load_text(&text).unwrap_err();
            assert!(msg.contains(bad), "{bad}: {msg}");
        }
    }

    /// The default is the ruled 97%, and an explicit value loads and is the
    /// figure the budget uses.
    #[test]
    fn fill_ceiling_defaults_to_97_percent_and_an_explicit_value_loads() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, LTO_BLOCK).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.backends.lto[0].fill_ceiling, 0.97);
        assert_eq!(
            cfg.backends.lto[0].fill_budget_bytes(2_500_000_000_000),
            2_425_000_000_000
        );
        std::fs::write(&path, format!("{LTO_BLOCK}fill_ceiling = 0.9\n")).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.backends.lto[0].fill_ceiling, 0.9);
    }

    /// A ceiling outside (0, 1] is a config error, not a silent multiplier.
    #[test]
    fn a_fill_ceiling_outside_zero_to_one_is_refused() {
        for bad in ["0", "1.2", "-0.5"] {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join("config.toml");
            std::fs::write(&path, format!("{LTO_BLOCK}fill_ceiling = {bad}\n")).unwrap();
            let msg = Config::load(&path).unwrap_err().to_string();
            assert!(msg.contains("fill_ceiling"), "{bad} -> {msg}");
            assert!(msg.contains("out of range"), "{bad} -> {msg}");
        }
    }

    #[test]
    fn parse_fill_ceiling_takes_a_fraction_or_a_percentage() {
        assert_eq!(parse_fill_ceiling("0.97"), Ok(0.97));
        assert_eq!(parse_fill_ceiling("97%"), Ok(0.97));
        assert_eq!(parse_fill_ceiling("100%"), Ok(1.0));
        assert!(parse_fill_ceiling("101%").is_err());
        assert!(parse_fill_ceiling("0").is_err());
        assert!(parse_fill_ceiling("most").is_err());
    }

    // ---- issue #479: the post-warning room and the slice cap ----

    /// A config with one drive `d` whose `post_warning_bytes` is `room` (or
    /// absent), and `defaults.slice_size` / extra text as given.
    fn room_config(room: Option<&str>, slice_size: &str, extra: &str) -> String {
        let key = room
            .map(|r| format!("post_warning_bytes = \"{r}\"\n"))
            .unwrap_or_default();
        format!("[defaults]\nslice_size = \"{slice_size}\"\n\n{LTO_BLOCK}{key}{extra}")
    }

    fn load_text(text: &str) -> std::result::Result<Config, String> {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        Config::load(&path).map_err(|e| e.to_string())
    }

    /// The key is optional, decimal like `capacity_override`, and read back as
    /// bytes; a bare byte count and the suffixes the capacity parser takes
    /// all load.
    #[test]
    fn post_warning_bytes_is_optional_and_decimal() {
        let cfg = load_text(&room_config(None, "1G", "")).unwrap();
        assert_eq!(cfg.backends.lto[0].post_warning_bytes, None);
        assert_eq!(cfg.backends.lto[0].post_warning_room_bytes().unwrap(), None);
        for (text, bytes) in [
            ("99008M", 99_008_000_000u64),
            ("99G", 99_000_000_000),
            ("99.008GB", 99_008_000_000),
            ("2500000000", 2_500_000_000),
            // ADR-0012 item 212: the IEC spellings are binary, as they say.
            ("99008MiB", 99_008 * 1024 * 1024),
            ("92GiB", 92 * 1024 * 1024 * 1024),
        ] {
            let cfg = load_text(&room_config(Some(text), "1M", "")).unwrap();
            assert_eq!(
                cfg.backends.lto[0].post_warning_room_bytes().unwrap(),
                Some(bytes),
                "{text}"
            );
        }
    }

    /// ADR-0012 item 212 (OQ18): a bare or SI suffix keeps each field's own
    /// meaning — `G` is 2^30 in the data sizes (`slice_size`, `enospc_buffer`)
    /// and 10^9 in the amounts of tape (`capacity_override`,
    /// `post_warning_bytes`) — and `GiB` is 2^30 in all four.
    #[test]
    fn g_keeps_each_size_fields_meaning_and_gib_is_binary_everywhere() {
        const GIB: u64 = 1 << 30;
        const GB: u64 = 1_000_000_000;
        for (suffix, data, tape) in [("G", GIB, GB), ("GiB", GIB, GIB)] {
            let cfg = load_text(&room_config(
                Some(&format!("40{suffix}")),
                &format!("1{suffix}"),
                &format!("enospc_buffer = \"2{suffix}\"\ncapacity_override = \"3000{suffix}\"\n"),
            ))
            .unwrap();
            let b = &cfg.backends.lto[0];
            assert_eq!(
                crate::staging::parse_size_to_bytes(&cfg.defaults.slice_size).unwrap() as u64,
                data,
                "slice_size 1{suffix}"
            );
            assert_eq!(
                crate::staging::parse_size_to_bytes(&b.enospc_buffer).unwrap() as u64,
                2 * data,
                "enospc_buffer 2{suffix}"
            );
            assert_eq!(
                b.post_warning_room_bytes().unwrap(),
                Some(40 * tape),
                "post_warning_bytes 40{suffix}"
            );
            assert_eq!(
                b.planning_capacity_bytes(None).unwrap(),
                3000 * tape,
                "capacity_override 3000{suffix}"
            );
        }
    }

    /// ADR-0012 item 113: the plan bound is the capacity it is given — the
    /// cartridge's, whole — and only when the drive declares
    /// `post_warning_bytes`, whatever the room's own size.
    #[test]
    fn the_plan_bound_is_the_whole_capacity_only_with_post_warning_bytes() {
        let lto6 = 2_500_000_000_000u64;
        let without = load_text(&room_config(None, "1G", "")).unwrap();
        assert_eq!(
            without.backends.lto[0].plan_bound_bytes(lto6).unwrap(),
            None
        );
        for room in ["99008M", "3G"] {
            let with = load_text(&room_config(Some(room), "1G", "")).unwrap();
            let b = &with.backends.lto[0];
            assert_eq!(b.plan_bound_bytes(lto6).unwrap(), Some(lto6), "{room}");
            // The capacity is the cartridge's, not the drive's: an LTO-5
            // cartridge in this LTO-6 drive is bounded at its own capacity.
            assert_eq!(
                b.plan_bound_bytes(1_500_000_000_000).unwrap(),
                Some(1_500_000_000_000)
            );
        }
    }

    /// `planning_tape_budget` carries the bound; its `bytes` and `describe()`
    /// stay the fill ceiling's, so `stage create`'s one-unit limit and every
    /// other reader of them are unchanged.
    #[test]
    fn the_planning_budget_carries_the_plan_bound_and_keeps_the_fill_ceilings_figures() {
        let without = load_text(&room_config(None, "1G", "")).unwrap();
        let t = without.backends.lto[0].planning_tape_budget(None).unwrap();
        assert_eq!(t.plan_bound_bytes, None);
        assert_eq!(t.packing_bytes(), t.bytes);
        assert_eq!(t.describe_packing(), t.describe());

        let with = load_text(&room_config(Some("99008M"), "1G", "")).unwrap();
        let b = with.backends.lto[0].planning_tape_budget(None).unwrap();
        assert_eq!(b.plan_bound_bytes, Some(b.capacity_bytes));
        assert_eq!((b.bytes, b.describe()), (t.bytes, t.describe()));
        assert_eq!(b.packing_bytes(), b.capacity_bytes);
        assert!(b.packing_bytes() > b.bytes);
        let text = b.describe_packing();
        assert!(
            text.starts_with(&b.describe())
                && text.contains(&format!("({} bytes)", b.capacity_bytes))
                && text.contains("post_warning_bytes")
                && text.contains("ADR-0012 items 113, 288 and 289"),
            "{text}"
        );
        // Another generation's cartridge is bounded at its own capacity.
        let lto5 = with.backends.lto[0]
            .planning_tape_budget(Some("LTO-5"))
            .unwrap();
        assert_eq!(lto5.plan_bound_bytes, Some(lto5.capacity_bytes));
        assert!(lto5.capacity_bytes < b.capacity_bytes);
    }

    /// Validated at load, like the other sizes: a bad value, and zero, are
    /// refused naming the key and the drive; `config check`'s lenient report
    /// carries the same text.
    #[test]
    fn a_bad_post_warning_bytes_is_refused_naming_the_key_and_the_drive() {
        for bad in ["lots", "-5G", "12Q", "0"] {
            let text = room_config(Some(bad), "1M", "");
            let msg = load_text(&text).unwrap_err();
            assert!(
                msg.contains("backends.lto[0] (\"d\").post_warning_bytes"),
                "{bad}: {msg}"
            );
            let report = crate::policy::lenient_config::check(&text, Path::new("config.toml"));
            assert!(!report.valid, "{bad}");
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.contains("post_warning_bytes")),
                "{bad}: {:?}",
                report.problems
            );
        }
    }

    /// The key survives a round trip through the serializer (`init`'s
    /// `Config::save`) only when set; an unset key is not written.
    #[test]
    fn post_warning_bytes_is_written_only_when_set() {
        let mut cfg = load_text(&room_config(None, "1G", "")).unwrap();
        assert!(!toml::to_string_pretty(&cfg)
            .unwrap()
            .contains("post_warning_bytes"));
        cfg.backends.lto[0].post_warning_bytes = Some("40G".into());
        assert!(toml::to_string_pretty(&cfg)
            .unwrap()
            .contains("post_warning_bytes = \"40G\""));
    }

    /// Absent keys mean no check, however large the slice size; with the key
    /// on SOME drives, the smallest of those governs, and a drive without the
    /// key neither lifts nor lowers it.
    #[test]
    fn no_post_warning_bytes_means_no_slice_check_and_the_smallest_room_governs() {
        let cfg = load_text(&room_config(None, "10T", "")).unwrap();
        assert_eq!(cfg.smallest_post_warning_room(), None);
        assert_eq!(
            cfg.slice_cap_problem("defaults.slice_size", u64::MAX / 4),
            None
        );

        let two = format!(
            "{}\n[[backends.lto]]\nname = \"tight\"\ndevice_tape = \"/dev/zero\"\n\
             device_sg = \"/dev/zero\"\ngeneration = \"LTO-6\"\npost_warning_bytes = \"3G\"\n\
             \n[[backends.lto]]\nname = \"unmeasured\"\ndevice_tape = \"/dev/random\"\n\
             device_sg = \"/dev/random\"\ngeneration = \"LTO-6\"\n",
            room_config(Some("99G"), "1M", "")
        );
        let cfg = load_text(&two).unwrap();
        let room = cfg.smallest_post_warning_room().unwrap();
        assert_eq!(
            (room.backend.as_str(), room.text.as_str(), room.bytes),
            ("tight", "3G", 3_000_000_000)
        );
        // 1 GiB fits in half of 3 GB (1.5e9) with the seal; 2 GiB does not.
        assert_eq!(cfg.slice_cap_problem("x", 1 << 30), None);
        let msg = cfg.slice_cap_problem("x", 2 << 30).unwrap();
        assert!(msg.contains("backends.lto[\"tight\"]"), "{msg}");
    }

    /// `[defaults]`'s slice size over half the room is NOT a load error (a
    /// staging setting must never block a restore): the file loads, and the
    /// file-level check reports the problem, naming the key, the drive and the
    /// numbers, for `config check` (an error line, a non-zero exit) and `config
    /// set` to act on. A slice size that fits reports nothing.
    #[test]
    fn a_default_slice_size_over_half_the_room_loads_and_is_reported_as_a_slice_cap_problem() {
        // 2 GB of room: half is 1,000,000,000 bytes, below one 1 GiB slice.
        let text = room_config(Some("2G"), "1G", "");
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, &text).unwrap();
        let cfg = Config::load(&path).expect("the file loads: only staging is affected");
        let problems = cfg.slice_cap_problems(&path);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let msg = &problems[0];
        assert!(
            msg.contains("defaults.slice_size = 1.0 GiB (1073741824 bytes)")
                && msg.contains("backends.lto[\"d\"].post_warning_bytes = 2G (2000000000 bytes)")
                && msg.contains("1000000000 bytes")
                && msg.contains("Set slice_size = ")
                && msg.contains("ADR-0012 item 100"),
            "{msg}"
        );
        // The lenient report (config check's and config set's view) is VALID,
        // so nothing about the load changes, and carries the problem apart.
        let report = crate::policy::lenient_config::check(&text, &path);
        assert!(report.valid && report.problems.is_empty());
        assert_eq!(&report.slice_cap_problems, &problems);
        // 3 GB of room: half is 1.5e9; a 1 GiB slice and the seal fit.
        let ok = load_text(&room_config(Some("3G"), "1G", "")).unwrap();
        assert!(ok.slice_cap_problems(Path::new("config.toml")).is_empty());
    }

    /// An `[[archive_sets]]` entry's slice size is checked the same way and
    /// named by position and name; the file loads.
    #[test]
    fn an_archive_set_slice_size_over_half_the_room_is_reported_and_the_file_loads() {
        let extra = "\n[[archive_sets]]\nname = \"bulk\"\nslice_size = \"30G\"\n";
        let cfg = load_text(&room_config(Some("40G"), "1G", extra)).expect("loads");
        let problems = cfg.slice_cap_problems(Path::new("config.toml"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("archive_sets[0] (\"bulk\").slice_size = 30.0 GiB")
                && problems[0].contains("post_warning_bytes = 40G"),
            "{problems:?}"
        );
        let ok = "\n[[archive_sets]]\nname = \"bulk\"\nslice_size = \"2G\"\n";
        let cfg = load_text(&room_config(Some("40G"), "1G", ok)).unwrap();
        assert!(cfg.slice_cap_problems(Path::new("config.toml")).is_empty());
    }

    /// A config with the drive's room and `[defaults]` carrying `slice_size`
    /// and `compression`.
    fn cap_config(room: &str, slice_size: &str, compression: &str) -> Config {
        let text = room_config(Some(room), slice_size, "").replacen(
            "[defaults]\n",
            &format!("[defaults]\ncompression = \"{compression}\"\n"),
            1,
        );
        load_text(&text).unwrap()
    }

    /// The figure `slice_size = N` in a cap message.
    fn advised(msg: &str) -> u64 {
        let tail = msg
            .split("slice_size = ")
            .last()
            .filter(|_| msg.contains("Set slice_size = "))
            .unwrap_or_else(|| panic!("no 'Set slice_size = N' in: {msg}"));
        tail.split(' ').next().unwrap().parse().unwrap()
    }

    /// #588: the cap's advice is a value that is accepted when set: the
    /// figure is a multiple of 512 (#562), it passes the cap itself (for a
    /// packed staging the figure is the `slice_size`, never the bound), and
    /// one more block is refused. Three rooms, unpacked and each algorithm.
    #[test]
    fn the_caps_advice_is_a_slice_size_that_is_accepted_when_set() {
        for room in ["40GiB", "10GiB", "3GiB"] {
            for compression in ["none", "gzip", "xz", "zstd"] {
                let big = cap_config(room, "100G", compression);
                let problems = big.slice_cap_problems(Path::new("config.toml"));
                assert_eq!(problems.len(), 1, "{room} {compression}: {problems:?}");
                let n = advised(&problems[0]);
                assert_eq!(
                    slice_size_block_problem(n as i64),
                    None,
                    "{room} {compression}: {n}"
                );
                let set = cap_config(room, &n.to_string(), compression);
                assert!(
                    set.slice_cap_problems(Path::new("config.toml")).is_empty(),
                    "{room} {compression}: slice_size = {n} is refused again"
                );
                let one_more = cap_config(room, &(n + 512).to_string(), compression);
                assert!(
                    !one_more
                        .slice_cap_problems(Path::new("config.toml"))
                        .is_empty(),
                    "{room} {compression}: {n} is not the largest"
                );
                // The message `stage create` shows is the same function.
                let algo = (compression != "none").then_some(compression);
                assert_eq!(set.slice_cap_problem_for("s", n, algo), None);
                assert!(set.slice_cap_problem_for("s", n + 512, algo).is_some());
            }
        }
    }

    /// #588: `config check` sees what `stage create` sees. The largest
    /// unpacked `slice_size` is refused once `[defaults] compression` packs,
    /// and an archive set's own compression is judged too.
    #[test]
    fn config_check_applies_the_packed_bound_when_compression_is_set() {
        let max = max_settable_slice_size_within(10 * (1 << 30) / 2, false).unwrap();
        let none = cap_config("10GiB", &max.to_string(), "none");
        assert!(none.slice_cap_problems(Path::new("c.toml")).is_empty());
        let packed = cap_config("10GiB", &max.to_string(), "zstd");
        let problems = packed.slice_cap_problems(Path::new("c.toml"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("zstd's stated worst growth"),
            "{problems:?}"
        );
        // An archive set that packs, under defaults that do not.
        let extra = format!(
            "\n[[archive_sets]]\nname = \"bulk\"\nslice_size = \"{max}\"\ncompression = \"xz\"\n"
        );
        let cfg = load_text(&room_config(Some("10GiB"), "1G", &extra)).unwrap();
        let problems = cfg.slice_cap_problems(Path::new("c.toml"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("archive_sets[0]"), "{problems:?}");
    }

    /// The seal is accounted: the limit is on slice PLUS seal, so the largest
    /// slice size that fits is strictly below half the room by at least the
    /// seal allowance, one byte more is refused, and a slice of exactly half
    /// the room (which would fit without the seal) is refused.
    #[test]
    fn the_seal_and_the_encryption_overhead_are_inside_the_limit() {
        let half = 20_000_000_000u64;
        let max = max_slice_size_within(half).unwrap();
        assert!(max + SEAL_ALLOWANCE_BYTES <= half, "{max}");
        assert!(slice_bytes_on_tape(max) + SEAL_ALLOWANCE_BYTES <= half);
        assert!(slice_bytes_on_tape(max + 1) + SEAL_ALLOWANCE_BYTES > half);

        let mut cfg = load_text(&room_config(Some("40G"), "1M", "")).unwrap();
        assert_eq!(cfg.slice_cap_problem("s", max), None);
        assert!(cfg.slice_cap_problem("s", max + 1).is_some());
        assert!(
            cfg.slice_cap_problem("s", half).is_some(),
            "a slice of exactly half the room leaves no room for the seal"
        );
        // A room too small for even the seal: nothing fits, and the message
        // says so rather than offering a size.
        cfg.backends.lto[0].post_warning_bytes = Some("20M".into());
        let msg = cfg.slice_cap_problem("s", 1).unwrap();
        assert!(msg.contains("Even the seal alone does not fit"), "{msg}");
        assert_eq!(max_slice_size_within(SEAL_ALLOWANCE_BYTES), None);

        // On tape a 1 GiB slice is a little more than 1 GiB, in whole blocks.
        let on_tape = slice_bytes_on_tape(1 << 30);
        assert!(
            on_tape > (1 << 30) && on_tape.is_multiple_of(TAPE_BLOCK_BYTES),
            "{on_tape}"
        );
        assert!(on_tape < (1 << 30) + (1 << 20), "{on_tape}");
    }

    /// The allowance covers the real seal marker of a very large tape: 30,000
    /// files (a 30 TB LTO-10 cartridge in 1 GB slices), each entry as long as
    /// the generator makes them, padded to whole blocks.
    #[test]
    fn the_seal_allowance_covers_the_seal_of_a_thirty_terabyte_tape() {
        let files: Vec<crate::volume::layout::FrontIndexFile> = (0..30_000u32)
            .map(|i| crate::volume::layout::FrontIndexFile {
                position: i as i32,
                type_label: "data_slice",
                size_bytes: Some(1_073_741_824 + i as u64),
                sha256_encrypted: Some("f".repeat(64)),
            })
            .collect();
        let seal = crate::volume::layout::generate_seal_marker(
            "L10-0001",
            30_000,
            &"a".repeat(64),
            &files,
        );
        let padded = (seal.len() as u64).div_ceil(TAPE_BLOCK_BYTES) * TAPE_BLOCK_BYTES;
        assert!(
            padded + TAPE_BLOCK_BYTES <= SEAL_ALLOWANCE_BYTES,
            "a 30,000-file seal is {} bytes ({padded} padded); the allowance is {SEAL_ALLOWANCE_BYTES}",
            seal.len()
        );
    }

    /// `--fill-ceiling` replaces every block's ceiling for one command, and
    /// `None` changes nothing.
    /// Issue #421: `[health] read_error_rise_factor` defaults to the
    /// provisional 2.0 without the table, loads when set, and a factor
    /// below 1 (which would flag a FALLING rate) is refused by name.
    #[test]
    fn health_rise_factor_defaults_loads_and_refuses_below_one() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.health.is_none());
        assert_eq!(cfg.health().read_error_rise_factor, 2.0);
        std::fs::write(&path, "[health]\nread_error_rise_factor = 3.5\n").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().health().read_error_rise_factor,
            3.5
        );
        std::fs::write(&path, "[health]\nread_error_rise_factor = 0.5\n").unwrap();
        let msg = Config::load(&path).unwrap_err().to_string();
        assert!(msg.contains("health.read_error_rise_factor = 0.5"), "{msg}");
        assert!(msg.contains(">= 1"), "{msg}");
    }

    #[test]
    fn with_fill_ceiling_overrides_every_backend_for_one_command() {
        let mut cfg = Config::default();
        let mut b = backend_with("a", "/dev/nst0");
        b.fill_ceiling = 0.9;
        cfg.backends.lto.push(b);
        cfg.backends.lto.push(backend_with("b", "/dev/nst1"));
        let same = cfg.with_fill_ceiling(None);
        assert_eq!(same.backends.lto[0].fill_ceiling, 0.9);
        let over = cfg.with_fill_ceiling(Some(0.99));
        assert!(over.backends.lto.iter().all(|b| b.fill_ceiling == 0.99));
        assert_eq!(
            cfg.backends.lto[0].fill_ceiling, 0.9,
            "the original is untouched"
        );
    }

    /// The positive control for the refusals above: the new names load, and
    /// the values reach the fields every policy reader uses.
    #[test]
    fn a_config_with_the_new_min_copies_and_min_locations_names_loads() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[defaults]\nmin_copies = 3\nmin_locations = 1\n").unwrap();
        let cfg = Config::load(&path).expect("the renamed keys must load");
        assert_eq!(cfg.defaults.min_copies, 3);
        assert_eq!(cfg.defaults.min_locations, 1);

        let serialized = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(serialized.contains("min_copies = 2"), "{serialized}");
        assert!(serialized.contains("min_locations = 2"), "{serialized}");
        assert!(!serialized.contains("_for_tape_only"), "{serialized}");
    }

    /// ADR-0012 item 252 (#542): `init` writes no exclusion at all, so no
    /// file is left out of a unit unless the operator said so. A config that
    /// names patterns keeps them.
    #[test]
    fn init_writes_an_empty_exclusion_list_and_a_named_list_is_kept() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        Config::default().save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("global_excludes = []"), "{text}");
        assert!(Config::load(&path)
            .unwrap()
            .defaults
            .global_excludes
            .is_empty());

        std::fs::write(
            &path,
            "[defaults]\nglobal_excludes = [\"*.nfo\", \".cache/\"]\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(&path).unwrap().defaults.global_excludes,
            vec!["*.nfo".to_string(), ".cache/".to_string()]
        );
    }

    /// #542: a pattern the matcher rejects is refused at load, naming the
    /// pattern and the key, for `[defaults] global_excludes` and a
    /// collection's `exclude`.
    #[test]
    fn a_rejected_exclusion_pattern_is_refused_at_load_by_name() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        let err = Config::from_text("[defaults]\nglobal_excludes = [\"*.ok\", \"[\"]\n", &path)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("global_excludes") && err.contains("\"[\""),
            "{err}"
        );

        let err = Config::from_text(
            "[[collections]]\nname = \"c\"\nroot = \"/x\"\ntenant = \"t\"\nexclude = [\"[x\"]\n",
            &path,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("exclude") && err.contains("\"[x\""), "{err}");
    }

    #[test]
    fn config_load_rejects_an_unparseable_generation() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[backends.lto]]\nname = \"lto1\"\ndevice_tape = \"/dev/nst0\"\n\
             device_sg = \"/dev/sg0\"\ngeneration = \"not-a-generation\"\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(err.to_string().contains("generation"), "{err}");
    }

    // ---- issue #186: LTO-7-M8 is a medium format, never a drive declaration ----

    /// `Generation::parse` happily accepts `"LTO-7-M8"` — it is a real medium
    /// generation — but `Generation::can_write(Lto7M8, _)` is `false` for
    /// every medium, so a `[[backends.lto]]` entry declaring it can never
    /// write a single tape (issue #186). `Config::load` (via `size_problems`)
    /// must refuse it by name, the same as `drive add` does, rather than
    /// silently accepting a backend that is unusable the moment it is used.
    #[test]
    fn config_load_refuses_lto7_type_m_as_a_drive_generation() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[backends.lto]]\nname = \"lto1\"\ndevice_tape = \"/dev/nst0\"\n\
             device_sg = \"/dev/sg0\"\ngeneration = \"LTO-7-M8\"\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("LTO-8"), "{msg}");
        assert!(
            msg.to_lowercase().contains("cartridge") || msg.contains("Type M"),
            "{msg}"
        );
    }

    /// The drive that writes Type M cartridges is a real, still-accepted
    /// declaration — this must keep working.
    #[test]
    fn config_load_still_accepts_lto8_as_a_drive_generation() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[backends.lto]]\nname = \"lto1\"\ndevice_tape = \"/dev/nst0\"\n\
             device_sg = \"/dev/sg0\"\ngeneration = \"LTO-8\"\n",
        )
        .unwrap();
        Config::load(&path).expect("LTO-8 must still be accepted as a drive generation");
    }

    // ---- ADR-0010: resolve_lto_backend (strict) ----

    fn backend_with(name: &str, device_tape: &str) -> LtoBackendConfig {
        LtoBackendConfig {
            name: name.to_string(),
            device_tape: device_tape.to_string(),
            device_sg: "/dev/sg0".to_string(),
            generation: "LTO-6".to_string(),
            capacity_override: None,
            fill_ceiling: default_fill_ceiling(),
            enospc_buffer: default_enospc_buffer(),
            post_warning_bytes: None,
        }
    }

    // ---- issue #431: device_sg is optional, derived from device_tape ----

    /// The `[[backends.lto]]` table of a drive that cannot be in sysfs (a path
    /// that does not exist), with or without a declared `device_sg`.
    fn backend_toml(device_sg: Option<&str>) -> String {
        let sg = device_sg
            .map(|sg| format!("device_sg = \"{sg}\"\n"))
            .unwrap_or_default();
        format!(
            "[[backends.lto]]\nname = \"lto1\"\n\
             device_tape = \"/nonexistent/tapectl-sg-config/nst-fake-7\"\n{sg}generation = \"LTO-6\"\n"
        )
    }

    fn fake_sysfs_with(root: &Path, node: &str, sg: &str) {
        let dir = root.join(node).join("device").join("scsi_generic");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir(dir.join(sg)).unwrap();
    }

    /// A config without `device_sg` is valid — it is the supported way to say
    /// "derive it" — and the derivation fills it under a (fake) sysfs, for a
    /// tape node that exists.
    #[test]
    fn a_backend_without_device_sg_loads_and_is_derived() {
        let text = backend_toml(None);
        let mut config = Config::from_text(&text, Path::new("config.toml"))
            .expect("a backend with no device_sg must load");
        // The configured node does not exist: nothing is derived (and, with
        // its basename in no real /sys, nothing real could be), and loading
        // did not fail over it.
        assert_eq!(config.backends.lto[0].device_sg, "");

        let tmp = TempDir::new().unwrap();
        let sysfs = tmp.path().join("sys");
        fake_sysfs_with(&sysfs, "nst-fake-7", "sg13");
        // Positive control: the same fake tree answers once the node exists.
        let node = tmp.path().join("nst-fake-7");
        std::fs::File::create(&node).unwrap();
        config.backends.lto[0].device_tape = node.display().to_string();
        let filled = config.fill_derived_sg_nodes_under(&sysfs);
        assert_eq!(filled, vec!["lto1".to_string()]);
        assert_eq!(config.backends.lto[0].device_sg, "/dev/sg13");
    }

    /// The override wins: a written `device_sg` is kept, whatever sysfs says.
    #[test]
    fn a_written_device_sg_is_kept_over_the_derivation() {
        let text = backend_toml(Some("/dev/sg-written"));
        let mut config = Config::from_text(&text, Path::new("config.toml")).unwrap();
        let tmp = TempDir::new().unwrap();
        let sysfs = tmp.path().join("sys");
        fake_sysfs_with(&sysfs, "nst-fake-7", "sg13");
        // The tape node exists and sysfs names another sg node: the written
        // one still wins (the gates, not the fill, judge a mismatch).
        let node = tmp.path().join("nst-fake-7");
        std::fs::File::create(&node).unwrap();
        config.backends.lto[0].device_tape = node.display().to_string();
        assert!(config.fill_derived_sg_nodes_under(&sysfs).is_empty());
        assert_eq!(config.backends.lto[0].device_sg, "/dev/sg-written");
    }

    /// An explicit empty string cannot be told from an absent key after the
    /// parse, so it is refused at the parse, by name.
    #[test]
    fn an_explicit_empty_device_sg_is_refused_by_name() {
        let err = Config::from_text(&backend_toml(Some("")), Path::new("config.toml"))
            .expect_err("device_sg = \"\" must not load");
        let msg = err.to_string();
        assert!(msg.contains("device_sg is empty"), "{msg}");
        assert!(msg.contains("remove the line"), "{msg}");
    }

    /// The write path refuses an undeclared, underivable `device_sg` naming
    /// the backend, the field and the remedy — never an empty node. That is
    /// for a tape node that EXISTS (here a plain file, which the kernel
    /// binds no sg node to).
    #[test]
    fn resolve_lto_backend_refuses_an_underivable_device_sg_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("nst-not-a-drive");
        std::fs::write(&node, b"").unwrap();
        let node = node.to_str().unwrap();
        let toml = backend_toml(None).replace("/nonexistent/tapectl-sg-config/nst-fake-7", node);
        assert!(toml.contains(node), "fixture edit took: {toml}");
        let config = Config::from_text(&toml, Path::new("config.toml")).unwrap();
        for device in [None, Some(node)] {
            let msg = resolve_lto_backend(&config, device)
                .unwrap_err()
                .to_string();
            assert!(msg.contains("lto1"), "{msg}");
            assert!(msg.contains("device_sg is not set"), "{msg}");
            assert!(msg.contains("cannot be derived"), "{msg}");
            assert!(msg.contains("Set device_sg"), "{msg}");
        }
    }

    /// Review 17 U1: the same config with the tape node ABSENT is a drive
    /// that is off. It is refused as that, in the one sentence, and not as a
    /// configuration error whose remedy is a `/dev/sgN` number.
    #[test]
    fn resolve_lto_backend_says_no_drive_answers_for_an_absent_node_with_no_device_sg() {
        const NODE: &str = "/nonexistent/tapectl-sg-config/nst-fake-7";
        let config = Config::from_text(&backend_toml(None), Path::new("config.toml")).unwrap();
        for device in [None, Some(NODE)] {
            let err = resolve_lto_backend(&config, device).unwrap_err();
            assert!(
                matches!(&err, TapectlError::NoDriveAnswers { device, .. } if device == NODE),
                "{err:?}"
            );
            let msg = err.to_string();
            assert_eq!(
                msg,
                crate::tape::drive_identity::no_drive_answers(
                    NODE,
                    "No such file or directory (os error 2)"
                )
            );
            assert!(!msg.contains("device_sg"), "{msg}");
        }
        // A backend that names its sg node resolves from the config alone,
        // drive or no drive: a plan and a preview need no more.
        let named = Config::from_text(
            &backend_toml(Some("/nonexistent/tapectl-sg-config/sg-fake-7")),
            Path::new("config.toml"),
        )
        .unwrap();
        resolve_lto_backend(&named, None).expect("resolved from the config alone");
    }

    /// ADR-0012 item 214: a plan resolves the drive the write path refuses
    /// above — undeclared, underivable `device_sg`, a `device_tape` that does
    /// not exist — by its configuration alone, and plans its generation.
    #[test]
    fn a_plan_resolves_a_drive_the_write_path_refuses() {
        let config = Config::from_text(&backend_toml(None), Path::new("config.toml")).unwrap();
        assert!(
            resolve_lto_backend(&config, None).is_err(),
            "the write refuses"
        );
        for device in [None, Some("/nonexistent/tapectl-sg-config/nst-fake-7")] {
            let b = resolve_planning_backend(&config, device).unwrap();
            assert_eq!(b.name, "lto1", "{device:?}");
            assert_eq!(
                b.planning_capacity_bytes(None).unwrap(),
                2_500_000_000_000,
                "the drive's own generation, LTO-6"
            );
        }
        // A device no drive is configured at is still an error naming them.
        let msg = resolve_planning_backend(&config, Some("/dev/other"))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("nst-fake-7"), "{msg}");
    }

    /// With no drive configured, `--generation` stands in for one (its
    /// defaults, the flag's fill ceiling); without it the error names both
    /// ways on and the real config file.
    #[test]
    fn with_no_drive_a_plan_takes_the_generation_or_names_both_ways_on() {
        let config = Config::from_text("", Path::new("/srv/home/config.toml")).unwrap();
        let msg = resolve_planning_backend(&planning_config(&config, None, None), None)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("/srv/home/config.toml"), "{msg}");
        assert!(msg.contains("--generation"), "{msg}");
        assert!(msg.contains("tapectl drive add"), "{msg}");

        let planning = planning_config(&config, Some("LTO-5"), None).with_fill_ceiling(Some(0.9));
        let b = resolve_planning_backend(&planning, None).unwrap();
        assert_eq!(b.name, PLANNING_STAND_IN);
        let tape = b.planning_tape_budget(Some("LTO-5")).unwrap();
        assert_eq!(tape.capacity_bytes, 1_500_000_000_000);
        assert_eq!(
            tape.fill_ceiling, 0.9,
            "--fill-ceiling reaches the stand-in"
        );
        assert_eq!(tape.plan_bound_bytes, None, "no post_warning_bytes");
        // A configured drive is never replaced, and a --device that names
        // none gets no stand-in.
        let with = Config::from_text(&backend_toml(Some("/dev/sg5")), Path::new("c.toml")).unwrap();
        assert_eq!(
            planning_config(&with, Some("LTO-5"), None)
                .backends
                .lto
                .len(),
            1
        );
        assert!(planning_config(&config, Some("LTO-5"), Some("/dev/x"))
            .backends
            .lto
            .is_empty());
    }

    /// The same config with a declared node resolves — the positive control
    /// for the refusal above.
    #[test]
    fn resolve_lto_backend_accepts_a_declared_device_sg() {
        let config =
            Config::from_text(&backend_toml(Some("/dev/sg5")), Path::new("config.toml")).unwrap();
        assert_eq!(resolve_lto_backend(&config, None).unwrap().name, "lto1");
    }

    /// A read path (DR must work) does not refuse: it drops the backend, as it
    /// does for a proven mismatch, and the device is still the one asked for.
    #[test]
    fn resolve_device_drops_a_backend_with_an_underivable_device_sg() {
        let config = Config::from_text(&backend_toml(None), Path::new("config.toml")).unwrap();
        let (dev, backend) = resolve_device(&config, None).unwrap();
        assert_eq!(dev, "/nonexistent/tapectl-sg-config/nst-fake-7");
        assert!(backend.is_none(), "an unusable sg node leaves no backend");
    }

    /// The derived node is the process's view of the kernel, never part of
    /// the file: a config whose `device_sg` is empty serializes without the
    /// key, so no save can write an empty `device_sg = ""` that would not
    /// load again.
    #[test]
    fn an_empty_device_sg_is_not_serialized() {
        let config = Config::from_text(&backend_toml(None), Path::new("config.toml")).unwrap();
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(!text.contains("device_sg"), "{text}");
        Config::from_text(&text, Path::new("config.toml")).expect("and it loads again");
    }

    #[test]
    fn resolve_lto_backend_with_device_matches_by_string() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        let b = resolve_lto_backend(&config, Some("/dev/null")).unwrap();
        assert_eq!(b.name, "a");
    }

    #[test]
    fn resolve_lto_backend_with_device_and_no_match_errors_naming_configured() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        let err = resolve_lto_backend(&config, Some("/dev/nonexistent-xyz")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/dev/null"), "{msg}");
        assert!(msg.contains("/dev/nonexistent-xyz"), "{msg}");
    }

    #[test]
    fn resolve_lto_backend_no_device_sole_backend_is_used() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        let b = resolve_lto_backend(&config, None).unwrap();
        assert_eq!(b.name, "a");
    }

    #[test]
    fn resolve_lto_backend_no_device_zero_backends_is_no_lto_backend_error() {
        let config = Config::default();
        let err = resolve_lto_backend(&config, None).unwrap_err();
        assert!(err.to_string().contains("no LTO drive configured"));
    }

    /// ADR-0012 item 214: the missing-drive error names the config file in
    /// use (the one the config was loaded from, wherever the home is) and
    /// the command that adds a drive; so does the read path's, which asks
    /// for --device first.
    #[test]
    fn the_missing_drive_errors_name_the_real_config_file_and_drive_add() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("elsewhere").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[defaults]\nslice_size = \"1G\"\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.source_file.as_deref(), Some(path.as_path()));

        let write = resolve_lto_backend(&config, None).unwrap_err().to_string();
        assert!(write.contains("no LTO drive configured"), "{write}");
        assert!(write.contains(&path.display().to_string()), "{write}");
        assert!(write.contains("`tapectl drive add --name"), "{write}");
        assert!(!write.contains("~/.tapectl"), "{write}");

        let read = resolve_device(&config, None).unwrap_err().to_string();
        assert!(read.contains("no drive configured"), "{read}");
        assert!(read.contains(&path.display().to_string()), "{read}");
        assert!(read.contains("--device"), "{read}");
        assert!(read.contains("`tapectl drive add`"), "{read}");

        // Built in memory, it says where the file is by default.
        let bare = resolve_lto_backend(&Config::default(), None)
            .unwrap_err()
            .to_string();
        assert!(bare.contains("~/.tapectl/config.toml"), "{bare}");
    }

    #[test]
    fn resolve_lto_backend_no_device_multiple_backends_errors_naming_them() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        config.backends.lto.push(backend_with("b", "/dev/zero"));
        let err = resolve_lto_backend(&config, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains('a') && msg.contains('b'), "{msg}");
        assert!(msg.contains("--device"), "{msg}");
        // Review 15 UX1-2: each drive's name with the path `--device` takes.
        assert!(msg.contains("a = /dev/null, b = /dev/zero"), "{msg}");
        assert!(msg.contains("takes the drive's tape device path"), "{msg}");
    }

    /// ADR-0012 item 365 (Q23, review 15 UX1-2): `--device` naming no
    /// configured drive lists each drive as `name = path`, and a drive's name
    /// given there is said to be a name, not accepted (names are not taken
    /// yet).
    #[test]
    fn resolve_lto_backend_unknown_device_lists_name_equals_path() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("lto6", "/dev/null"));
        config.backends.lto.push(backend_with("lto8", "/dev/zero"));
        let msg = resolve_lto_backend(&config, Some("/dev/nst9"))
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("no [[backends.lto]] entry has device_tape = /dev/nst9"),
            "{msg}"
        );
        assert!(
            msg.contains("(configured: lto6 = /dev/null, lto8 = /dev/zero)"),
            "{msg}"
        );
        assert!(!msg.contains("is a drive's name"), "{msg}");
        let by_name = resolve_lto_backend(&config, Some("lto8"))
            .unwrap_err()
            .to_string();
        assert!(
            by_name.contains(
                "\"lto8\" is a drive's name; --device takes its tape device path: \
                 --device /dev/zero"
            ),
            "{by_name}"
        );
        // The control: the path itself resolves.
        assert_eq!(
            resolve_lto_backend(&config, Some("/dev/zero"))
                .unwrap()
                .name,
            "lto8"
        );
    }

    /// Issue #272: the #261 leniency invariant was purely positional — a
    /// `matches!` gate in `main.rs` keeps every command that CAN reach
    /// `resolve_lto_backend` off `Config::load_tolerating_backend_ambiguity`,
    /// but `resolve_lto_backend` itself never re-checked, so a future
    /// caller of the lenient loader that also resolves a write backend
    /// would silently inherit the ambiguity (issue #222's shape, on a
    /// write path). This is exactly the case `main.rs`'s `matches!` gate
    /// cannot express: build a `Config` via the lenient loader directly
    /// and hand it straight to `resolve_lto_backend`, bypassing `main.rs`
    /// entirely.
    ///
    /// Confirmed red against unfixed code (2026-09-21): both assertions
    /// below failed with `resolve_lto_backend(&config, None)` returning
    /// `Ok(&config.backends.lto[0])` ("a") instead of refusing — the
    /// `.find(...)` silently picked whichever backend happened to be
    /// first, never noticing the collision.
    #[test]
    fn resolve_lto_backend_refuses_an_ambiguous_config_from_the_lenient_loader() {
        let dev_dir = TempDir::new().unwrap();
        let real = dev_dir.path().join("nst0");
        std::fs::File::create(&real).unwrap();
        let by_id = dev_dir.path().join("scsi-XYZZY-nst");
        std::os::unix::fs::symlink(&real, &by_id).unwrap();

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[[backends.lto]]\nname = \"a\"\ndevice_tape = \"{}\"\n\
                 device_sg = \"/dev/sg0\"\ngeneration = \"LTO-6\"\n\
                 \n[[backends.lto]]\nname = \"b\"\ndevice_tape = \"{}\"\n\
                 device_sg = \"/dev/sg1\"\ngeneration = \"LTO-6\"\n",
                real.display(),
                by_id.display(),
            ),
        )
        .unwrap();

        // #272 must not weaken this: the strict loader still refuses
        // outright.
        Config::load(&path).expect_err("Config::load must still refuse this collision");

        // Issue #261's lenient door survives it, as designed.
        let config = Config::load_tolerating_backend_ambiguity(&path)
            .expect("the lenient loader must survive the collision (issue #261)");

        // resolve_lto_backend must refuse it too — with no --device, where
        // the bare `.find` would otherwise pick the first entry silently —
        let err_no_device = resolve_lto_backend(&config, None).unwrap_err();
        assert!(
            err_no_device
                .to_string()
                .contains("both resolve to device_tape"),
            "{err_no_device}"
        );
        // — and with an explicit --device naming the colliding drive,
        // where two entries both match it.
        let err_with_device =
            resolve_lto_backend(&config, Some(real.to_str().unwrap())).unwrap_err();
        assert!(
            err_with_device
                .to_string()
                .contains("both resolve to device_tape"),
            "{err_with_device}"
        );
    }

    // ---- issue #168: `capacity_override` is decimal, matching the
    // generation table (ADR-0012 "cartridge capacities are decimal; data
    // sizes are binary"). `planning_capacity_bytes` is the one place this
    // config field turns into bytes for `volume plan` / `collection
    // plan`/`run`'s planning path. ----

    #[test]
    fn planning_capacity_bytes_parses_the_override_as_decimal() {
        let mut backend = backend_with("a", "/dev/null");
        backend.capacity_override = Some("2.5T".to_string());
        assert_eq!(
            backend.planning_capacity_bytes(None).unwrap(),
            2_500_000_000_000,
            "\"2.5T\" must mean the marketed 2.5 TB (10^12), not the binary \
             parser's 2,748,779,069,440"
        );
    }

    #[test]
    fn planning_capacity_bytes_override_matches_the_generation_tables_own_unit() {
        let mut backend = backend_with("a", "/dev/null");
        backend.capacity_override = Some("2.5T".to_string());
        assert_eq!(
            backend.planning_capacity_bytes(None).unwrap(),
            crate::media::Generation::Lto6.native_capacity_bytes(),
            "a declared 2.5T override on an LTO-6 backend must equal the \
             table's own decimal figure exactly"
        );
    }

    // ---- ADR-0010: resolve_device (lenient) ----

    #[test]
    fn resolve_device_with_device_never_errors_even_with_zero_backends() {
        let config = Config::default();
        let (device, backend) = resolve_device(&config, Some("/dev/whatever")).unwrap();
        assert_eq!(device, "/dev/whatever");
        assert!(backend.is_none());
    }

    #[test]
    fn resolve_device_with_device_finds_a_matching_backend() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        let (device, backend) = resolve_device(&config, Some("/dev/null")).unwrap();
        assert_eq!(device, "/dev/null");
        assert_eq!(backend.unwrap().name, "a");
    }

    #[test]
    fn resolve_device_with_device_and_no_matching_backend_returns_none_not_error() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        let (device, backend) = resolve_device(&config, Some("/dev/nonexistent-xyz")).unwrap();
        assert_eq!(device, "/dev/nonexistent-xyz");
        assert!(backend.is_none());
    }

    #[test]
    fn resolve_device_no_device_sole_backend_is_used() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        let (device, backend) = resolve_device(&config, None).unwrap();
        assert_eq!(device, "/dev/null");
        assert_eq!(backend.unwrap().name, "a");
    }

    #[test]
    fn resolve_device_no_device_zero_backends_errors() {
        let config = Config::default();
        let err = resolve_device(&config, None).unwrap_err();
        assert!(err.to_string().contains("no drive configured"));
    }

    #[test]
    fn resolve_device_no_device_multiple_backends_errors_naming_them() {
        let mut config = Config::default();
        config.backends.lto.push(backend_with("a", "/dev/null"));
        config.backends.lto.push(backend_with("b", "/dev/zero"));
        let err = resolve_device(&config, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains('a') && msg.contains('b'), "{msg}");
        assert!(msg.contains("--device"), "{msg}");
        // Review 15 UX1-2: each drive's name with the path `--device` takes.
        assert!(msg.contains("a = /dev/null, b = /dev/zero"), "{msg}");
        assert!(msg.contains("takes the drive's tape device path"), "{msg}");
    }

    // ---- issue #172: logging.level / logging.format wired into tracing ----

    /// This is the acceptance test for "`logging.level = \"debug\"` actually
    /// changes the emitted level": the pure function `main.rs`'s subscriber
    /// setup calls to pick a `tracing::Level` must actually return DEBUG for
    /// `level = "debug"`, not silently fall back to the default. Every
    /// `VALID_LOG_LEVELS` entry is checked, not just one, since a
    /// hand-written match arm is exactly the kind of code that gets one
    /// variant wrong.
    #[test]
    fn tracing_level_maps_every_valid_level_string() {
        let cases = [
            ("trace", tracing::Level::TRACE),
            ("debug", tracing::Level::DEBUG),
            ("info", tracing::Level::INFO),
            ("warn", tracing::Level::WARN),
            ("error", tracing::Level::ERROR),
        ];
        for (value, expected) in cases {
            let cfg = LoggingConfig {
                level: value.to_string(),
                format: default_log_format(),
            };
            assert_eq!(cfg.tracing_level(), expected, "level = {value:?}");
        }
    }

    #[test]
    fn default_logging_config_reproduces_the_pre_172_hardcoded_behaviour() {
        // Before #172, main.rs's subscriber ran at a hardcoded WARN
        // threshold with tracing_subscriber's own default ("full") text
        // formatter. Wiring the keys must not silently change that for
        // every install that has not touched [logging] — a fresh `init`'s
        // config carries exactly these defaults.
        let cfg = LoggingConfig::default();
        assert_eq!(cfg.tracing_level(), tracing::Level::WARN);
        assert_eq!(cfg.format, "full");
    }

    #[test]
    fn validate_log_level_accepts_every_valid_level() {
        for level in VALID_LOG_LEVELS {
            assert!(validate_log_level(level).is_ok(), "{level}");
        }
    }

    #[test]
    fn validate_log_level_rejects_garbage() {
        let err = validate_log_level("verbose").unwrap_err();
        assert!(err.contains("verbose"), "{err}");
    }

    #[test]
    fn validate_log_format_accepts_every_valid_format() {
        for format in VALID_LOG_FORMATS {
            assert!(validate_log_format(format).is_ok(), "{format}");
        }
    }

    #[test]
    fn validate_log_format_rejects_garbage() {
        let err = validate_log_format("xml").unwrap_err();
        assert!(err.contains("xml"), "{err}");
    }

    #[test]
    fn config_load_rejects_a_bad_logging_level_naming_the_file_and_key() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[logging]\nlevel = \"verbose\"\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("logging.level"), "{msg}");
        assert!(msg.contains("verbose"), "{msg}");
    }

    #[test]
    fn config_load_rejects_a_bad_logging_format_naming_the_file_and_key() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[logging]\nformat = \"xml\"\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("logging.format"), "{msg}");
        assert!(msg.contains("xml"), "{msg}");
    }

    /// A config that only sets the two wired keys, and nothing else, must
    /// load cleanly — proving the wiring did not accidentally make
    /// `[logging]` a required section or change any other field's default.
    #[test]
    fn a_config_with_only_valid_logging_keys_loads() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[logging]\nlevel = \"debug\"\nformat = \"json\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.logging.tracing_level(), tracing::Level::DEBUG);
        assert_eq!(cfg.logging.format, "json");
    }

    // ---- ADR-0012 2026-09-24 item 7: [host_check] ----

    #[test]
    fn host_check_absent_means_every_default() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.host_check.is_none());
        assert_eq!(cfg.host_check(), HostCheckConfig::default());
        assert!(cfg.host_check().contender_units.is_empty());
        assert!(cfg
            .host_check()
            .contender_processes
            .contains(&"cargo".to_string()));
    }

    #[test]
    fn host_check_keys_parse_and_unset_ones_keep_their_defaults() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[host_check]\n\
             contender_units = [\"homorg-db-suite.timer\"]\n\
             max_load_per_cpu = 0.5\n\
             min_available_mb = 4096\n",
        )
        .unwrap();
        let hc = Config::load(&path).unwrap().host_check();
        assert_eq!(hc.contender_units, ["homorg-db-suite.timer"]);
        assert_eq!(hc.max_load_per_cpu, 0.5);
        assert_eq!(hc.min_available_mb, 4096);
        assert_eq!(
            hc.contender_processes,
            HostCheckConfig::default().contender_processes
        );
        assert_eq!(hc.max_io_pressure_pct, 10.0);
    }

    /// Issue #171 / ADR-0012: unknown keys are errors everywhere — the new
    /// table is no exception.
    #[test]
    fn host_check_refuses_an_unknown_key_by_name() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[host_check]\nmax_load = 2.0\n").unwrap();
        let msg = Config::load(&path).unwrap_err().to_string();
        assert!(msg.contains("max_load"), "{msg}");
        assert!(msg.contains("unknown field"), "{msg}");
        // `config check`'s lenient path names it the same way.
        let report = crate::policy::lenient_config::check("[host_check]\nmax_load = 2.0\n", &path);
        assert!(!report.valid);
        assert!(
            report
                .problems
                .iter()
                .any(|p| p == "unknown key: host_check.max_load"),
            "{:?}",
            report.problems
        );
    }

    #[test]
    fn host_check_refuses_thresholds_that_are_switches() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        for (body, key) in [
            ("max_load_per_cpu = 0.0", "host_check.max_load_per_cpu"),
            ("max_load_per_cpu = -1.0", "host_check.max_load_per_cpu"),
            (
                "max_memory_pressure_pct = 0.0",
                "host_check.max_memory_pressure_pct",
            ),
            (
                "max_io_pressure_pct = 101.0",
                "host_check.max_io_pressure_pct",
            ),
        ] {
            std::fs::write(&path, format!("[host_check]\n{body}\n")).unwrap();
            let msg = Config::load(&path).unwrap_err().to_string();
            assert!(msg.contains(key), "{body}: {msg}");
        }
    }

    /// `init` appends the table commented out: it must parse, declare
    /// nothing, and leave every default in force — and a fresh config must
    /// not serialize the defaults as a live table.
    #[test]
    fn the_host_check_example_is_inert_and_init_serializes_no_live_table() {
        let mut text = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!text.contains("[host_check]"), "{text}");
        text.push_str(LTO_BACKEND_EXAMPLE);
        text.push_str(HOST_CHECK_EXAMPLE);
        let cfg: Config = toml::from_str(&text).expect("config + examples must parse");
        assert!(cfg.host_check.is_none());
        // Uncommented, the example's values ARE the defaults.
        let live: String = HOST_CHECK_EXAMPLE
            .lines()
            .filter_map(|l| l.strip_prefix("# "))
            .filter(|l| l.starts_with('[') || l.contains(" = "))
            .map(|l| format!("{l}\n"))
            .collect();
        let cfg: Config = toml::from_str(&live).expect("uncommented example must parse");
        assert_eq!(cfg.host_check, Some(HostCheckConfig::default()));
    }

    // ---- issue #215 finding 1: [compaction] range validation ----

    #[test]
    fn config_load_rejects_a_zero_tape_only_safety_multiplier() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[compaction]\ntape_only_safety_multiplier = 0\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("compaction.tape_only_safety_multiplier"),
            "{msg}"
        );
        assert!(msg.contains(">= 1"), "{msg}");
    }

    #[test]
    fn config_load_rejects_a_negative_tape_only_safety_multiplier() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[compaction]\ntape_only_safety_multiplier = -3\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("compaction.tape_only_safety_multiplier"),
            "{msg}"
        );
    }

    /// A `toml`-typed `i32` field never lets a fractional value reach our
    /// own range check at all — `toml::from_str` refuses it first, at
    /// structural-parse time. Documented here (rather than asserted from
    /// memory) so the claim in this issue's writeup is backed by an actual
    /// observed error string.
    #[test]
    fn config_load_rejects_a_fractional_tape_only_safety_multiplier_at_toml_parse_time() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[compaction]\ntape_only_safety_multiplier = 1.5\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        // Not our range-check wording (no ">= 1" phrase) — a structural
        // TOML/serde type error instead, confirming the value never reaches
        // `Config::range_problems`.
        assert!(!msg.contains(">= 1"), "{msg}");
    }

    #[test]
    fn config_load_rejects_a_zero_utilization_threshold() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[compaction]\nutilization_threshold = 0.0\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("compaction.utilization_threshold"), "{msg}");
    }

    /// Issue #368: `[staging] jobs` is 1 to 16, 1 by default.
    #[test]
    fn config_load_takes_staging_jobs_and_refuses_zero() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[staging]\njobs = 0\n").unwrap();
        let msg = Config::load(&path).unwrap_err().to_string();
        assert!(msg.contains("staging.jobs = 0"), "{msg}");
        std::fs::write(&path, "[staging]\njobs = 17\n").unwrap();
        assert!(Config::load(&path).is_err());
        std::fs::write(&path, "[staging]\njobs = 3\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().staging.jobs, 3);
        std::fs::write(&path, "[staging]\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().staging.jobs, 1);
    }

    #[test]
    fn config_load_rejects_a_negative_utilization_threshold() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[compaction]\nutilization_threshold = -0.1\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(err.to_string().contains("compaction.utilization_threshold"));
    }

    #[test]
    fn config_load_rejects_a_utilization_threshold_above_one() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[compaction]\nutilization_threshold = 1.5\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(err.to_string().contains("compaction.utilization_threshold"));
    }

    #[test]
    fn config_load_accepts_the_boundary_values_one_and_one_point_zero() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[compaction]\ntape_only_safety_multiplier = 1\nutilization_threshold = 1.0\n",
        )
        .unwrap();
        Config::load(&path).expect("1 and 1.0 are both legitimate boundary values");
    }

    // ---- issue #215 finding 2: [[archive_sets]] closed-set validation ----

    #[test]
    fn config_load_rejects_an_archive_set_with_a_bad_compression_value() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[archive_sets]]\nname = \"cold\"\ncompression = \"zstd \"\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("archive_sets[0]"), "{msg}");
        assert!(msg.contains("cold"), "{msg}");
        assert!(msg.contains("compression"), "{msg}");
    }

    #[test]
    fn config_load_rejects_an_archive_set_with_a_bad_checksum_mode() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[archive_sets]]\nname = \"cold\"\nchecksum_mode = \"sha256sums\"\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("archive_sets[0]"), "{msg}");
        assert!(msg.contains("cold"), "{msg}");
        assert!(msg.contains("checksum_mode"), "{msg}");
    }

    #[test]
    fn config_load_rejects_an_archive_set_with_an_unparseable_slice_size() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[archive_sets]]\nname = \"cold\"\nslice_size = \"not-a-size\"\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("archive_sets[0]"), "{msg}");
        assert!(msg.contains("slice_size"), "{msg}");
    }

    /// #493 (ADR-0012 items 149, 155): `copies_at` is a `[defaults]` key,
    /// empty (no target) when absent, and an `[[archive_sets]]` key, `None`
    /// ("the set does not say") when absent. The inline table and the
    /// sub-table are the same map; 0 is a legitimate count. `config check`'s
    /// lenient read finds nothing to report, and a default config writes no
    /// `copies_at` (so `init`'s file is unchanged) while a set one is
    /// written back.
    #[test]
    fn copies_at_loads_in_defaults_and_an_archive_set_in_either_spelling() {
        assert!(Config::default().defaults.copies_at.is_empty());
        assert!(load_text("[defaults]\n")
            .unwrap()
            .defaults
            .copies_at
            .is_empty());
        let want: BTreeMap<String, i64> = [("home".to_string(), 1), ("offsite".to_string(), 0)]
            .into_iter()
            .collect();

        let inline = "[defaults]\ncopies_at = { home = 1, offsite = 0 }\n\n\
                      [[archive_sets]]\nname = \"media\"\ncopies_at = { home = 1, offsite = 0 }\n\n\
                      [[archive_sets]]\nname = \"silent\"\nmin_copies = 3\n";
        let tables = "[defaults.copies_at]\nhome = 1\noffsite = 0\n\n\
                      [[archive_sets]]\nname = \"media\"\n\n\
                      [archive_sets.copies_at]\nhome = 1\noffsite = 0\n\n\
                      [[archive_sets]]\nname = \"silent\"\nmin_copies = 3\n";
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        for text in [inline, tables] {
            let cfg = load_text(text).unwrap();
            assert_eq!(cfg.defaults.copies_at, want, "{text}");
            assert_eq!(
                cfg.archive_sets[0].copies_at.as_ref(),
                Some(&want),
                "{text}"
            );
            assert_eq!(cfg.archive_sets[1].copies_at, None, "{text}");
            std::fs::write(&path, text).unwrap();
            let report = crate::policy::lenient_config::check(text, &path);
            assert!(report.valid, "{:?}", report.problems);
            assert!(report.problems.is_empty(), "{:?}", report.problems);
        }

        let written = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!written.contains("copies_at"), "{written}");
        let cfg = load_text(inline).unwrap();
        let again = toml::to_string_pretty(&cfg).unwrap();
        assert!(again.contains("[defaults.copies_at]"), "{again}");
        assert_eq!(
            load_text(&again).unwrap().defaults.copies_at,
            want,
            "a set map round-trips"
        );
    }

    /// #493: a negative count, a blank location name and a count that is not
    /// a whole number are refused, at either layer, by the load every
    /// command runs and by `config check`, naming the key.
    #[test]
    fn a_bad_copies_at_is_refused_by_name_in_defaults_and_an_archive_set() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        for (text, key, says) in [
            (
                "[defaults]\ncopies_at = { home = -1 }\n",
                "defaults.copies_at",
                "\"home\" = -1 must be >= 0",
            ),
            (
                "[defaults]\ncopies_at = { \"\" = 1 }\n",
                "defaults.copies_at",
                "blank location",
            ),
            (
                "[[archive_sets]]\nname = \"a\"\ncopies_at = { vault = -2 }\n",
                "archive_sets[0] (\"a\").copies_at",
                "\"vault\" = -2 must be >= 0",
            ),
        ] {
            let msg = load_text(text).unwrap_err();
            assert!(msg.contains(key), "{key}: {msg}");
            assert!(msg.contains(says), "{key}: {msg}");
            std::fs::write(&path, text).unwrap();
            let report = crate::policy::lenient_config::check(text, &path);
            assert!(!report.valid, "{key}");
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.contains(key) && p.contains(says)),
                "{key}: {:?}",
                report.problems
            );
        }
        let msg = load_text("[defaults]\ncopies_at = { home = 1.5 }\n").unwrap_err();
        assert!(msg.contains("copies_at"), "{msg}");
    }

    #[test]
    fn config_load_accepts_an_archive_set_with_valid_closed_set_values() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[archive_sets]]\nname = \"cold\"\ncompression = \"zstd\"\n\
             checksum_mode = \"sha256\"\nslice_size = \"250M\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).expect("valid closed-set values must still load");
        assert_eq!(cfg.archive_sets.len(), 1);
    }

    /// Issue #422: an `[[archive_sets]]` table's `verify_interval_days`
    /// below 1 makes `audit`'s `verify_age` always overdue and the readback
    /// age gate never continue a readback. `Config::load` refuses it naming
    /// the entry and the key, and `config check`'s lenient path names it
    /// too. One day is the smallest interval, and loads.
    #[test]
    fn config_load_refuses_an_archive_set_verify_interval_below_one_day() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        for days in [0, -7] {
            let body = format!(
                "[[archive_sets]]\nname = \"warm\"\nverify_interval_days = 30\n\n\
                 [[archive_sets]]\nname = \"cold\"\nverify_interval_days = {days}\n"
            );
            std::fs::write(&path, &body).unwrap();
            let msg = Config::load(&path).unwrap_err().to_string();
            assert!(
                msg.contains("archive_sets[1] (\"cold\").verify_interval_days"),
                "{msg}"
            );
            assert!(msg.contains(&format!("= {days}")), "{msg}");
            assert!(msg.contains(">= 1"), "{msg}");

            let report = crate::policy::lenient_config::check(&body, &path);
            assert!(!report.valid);
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.contains("verify_interval_days")),
                "{:?}",
                report.problems
            );
        }

        std::fs::write(
            &path,
            "[[archive_sets]]\nname = \"cold\"\nverify_interval_days = 1\n",
        )
        .unwrap();
        let cfg = Config::load(&path).expect("one day is a legitimate interval");
        assert_eq!(cfg.archive_sets[0].verify_interval_days, Some(1));
    }

    /// D18 (#548): `[defaults] drill_interval_days` resolves to 365 when
    /// absent (and is not written back), loads as a day count, and is refused
    /// below one day by name at load and by `config check`.
    #[test]
    fn drill_interval_days_resolves_and_a_bad_value_is_refused() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        assert_eq!(Config::default().defaults.drill_interval_days(), 365);
        std::fs::write(&path, "[defaults]\nmin_copies = 2\n").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().defaults.drill_interval_days(),
            365
        );
        let written = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!written.contains("drill_interval_days"), "{written}");
        std::fs::write(&path, "[defaults]\ndrill_interval_days = 90\n").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().defaults.drill_interval_days(),
            90
        );
        for days in [0, -7] {
            let body = format!("[defaults]\ndrill_interval_days = {days}\n");
            std::fs::write(&path, &body).unwrap();
            let msg = Config::load(&path).unwrap_err().to_string();
            assert!(
                msg.contains(&format!("defaults.drill_interval_days = {days}")),
                "{msg}"
            );
            let report = crate::policy::lenient_config::check(&body, &path);
            assert!(!report.valid);
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.contains("defaults.drill_interval_days")),
                "{:?}",
                report.problems
            );
        }
    }

    /// Issue #453 (ADR-0012 2026-10-15 later, item 66): `[defaults]
    /// verify_interval_days` is optional (365 when the key is absent, ADR-0012
    /// item 75, and written as such by `init`), loads as a day count, and is
    /// refused below one day by name — at load, in `config check`'s lenient path, and so in `config
    /// set` (which validates through the same collector).
    #[test]
    fn config_load_refuses_a_defaults_verify_interval_below_one_day() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");

        // Absent from the file: the code default, 365. `init` writes the
        // serialized default config, so the value in force is in the file.
        assert_eq!(Config::default().defaults.verify_interval_days, 365);
        std::fs::write(&path, "[defaults]\nmin_copies = 2\n").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().defaults.verify_interval_days,
            DEFAULT_VERIFY_INTERVAL_DAYS,
            "a [defaults] table that omits the key"
        );
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().defaults.verify_interval_days,
            365,
            "no [defaults] table at all"
        );
        let written = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(written.contains("verify_interval_days = 365"), "{written}");

        for days in [0, -7] {
            let body = format!("[defaults]\nverify_interval_days = {days}\n");
            std::fs::write(&path, &body).unwrap();
            let msg = Config::load(&path).unwrap_err().to_string();
            assert!(
                msg.contains(&format!("defaults.verify_interval_days = {days}")),
                "{msg}"
            );
            assert!(msg.contains(">= 1"), "{msg}");

            let report = crate::policy::lenient_config::check(&body, &path);
            assert!(!report.valid);
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.contains("defaults.verify_interval_days")),
                "{:?}",
                report.problems
            );
        }

        std::fs::write(&path, "[defaults]\nverify_interval_days = 365\n").unwrap();
        let cfg = Config::load(&path).expect("365 days is a legitimate interval");
        assert_eq!(cfg.defaults.verify_interval_days, 365);
        std::fs::write(&path, "[defaults]\nverify_interval_days = 1\n").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().defaults.verify_interval_days,
            1
        );
        // Round trip: a set value is written back.
        let again = toml::to_string_pretty(&cfg).unwrap();
        assert!(again.contains("verify_interval_days = 365"), "{again}");
    }

    /// ADR-0012 2026-10-16 item 75 (#455): a collection's `snapshot_command`
    /// and `release_command` load as strings and round-trip; an empty one is
    /// refused by name, a `release_command` with nothing to release is
    /// refused by name, `config check`'s lenient path lists both, and an
    /// unknown key beside them is still refused.
    #[test]
    fn config_load_checks_a_collections_snapshot_hook_keys() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        let head = "[[collections]]\nname = \"movies\"\nroot = \"/srv/movies\"\ntenant = \"t\"\n";

        std::fs::write(&path, head).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.collections[0].snapshot_command, None);
        assert_eq!(cfg.collections[0].release_command, None);
        assert!(!toml::to_string_pretty(&cfg).unwrap().contains("_command"));

        let body = format!(
            "{head}snapshot_command = \"/usr/local/bin/snap-take\"\n\
             release_command = \"/usr/local/bin/snap-drop\"\n"
        );
        std::fs::write(&path, &body).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.collections[0].snapshot_command.as_deref(),
            Some("/usr/local/bin/snap-take")
        );
        let again = toml::to_string_pretty(&cfg).unwrap();
        assert!(again.contains("release_command = \"/usr/local/bin/snap-drop\""));

        for (extra, needle) in [
            (
                "snapshot_command = \"  \"\n",
                "collections[0] (\"movies\").snapshot_command is empty",
            ),
            (
                "snapshot_command = \"x\"\nrelease_command = \"\"\n",
                "collections[0] (\"movies\").release_command is empty",
            ),
            (
                "release_command = \"drop\"\n",
                "collections[0] (\"movies\").release_command is set but snapshot_command is not",
            ),
        ] {
            let body = format!("{head}{extra}");
            std::fs::write(&path, &body).unwrap();
            let msg = Config::load(&path).unwrap_err().to_string();
            assert!(msg.contains(needle), "{needle}: {msg}");
            let report = crate::policy::lenient_config::check(&body, &path);
            assert!(!report.valid, "{extra}");
            assert!(
                report.problems.iter().any(|p| p.contains(needle)),
                "{:?}",
                report.problems
            );
        }

        // Unknown keys are refused as everywhere: a near miss is not ignored.
        std::fs::write(&path, format!("{head}snapshot_cmd = \"x\"\n")).unwrap();
        let msg = Config::load(&path).unwrap_err().to_string();
        assert!(msg.contains("snapshot_cmd"), "{msg}");
    }

    /// Issue #453 (the #452 review, catalog lens 8): a `min_copies` below 1
    /// is met by a unit with no copy at all (`audit`'s copy_count goes
    /// vacuous, the #440 release frees staging at once, the Tier-2 copy fact
    /// disappears), and a `min_locations` below 0 means nothing. Config
    /// load refuses each by name — `[defaults]` and an archive set's — and
    /// `config check`'s lenient path lists them all. 1 and 0 respectively
    /// are the smallest legitimate values and load.
    #[test]
    fn config_load_refuses_a_copy_floor_below_one_and_a_place_floor_below_zero() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");

        let refused = |body: &str, names: &str| {
            std::fs::write(&path, body).unwrap();
            let msg = Config::load(&path).unwrap_err().to_string();
            assert!(msg.contains(names), "{names}: {msg}");
            let report = crate::policy::lenient_config::check(body, &path);
            assert!(!report.valid, "{body}");
            assert!(
                report.problems.iter().any(|p| p.contains(names)),
                "{names}: {:?}",
                report.problems
            );
            msg
        };

        for copies in [0, -1] {
            let msg = refused(
                &format!("[defaults]\nmin_copies = {copies}\n"),
                &format!("defaults.min_copies = {copies}"),
            );
            assert!(msg.contains(">= 1"), "{msg}");
        }
        let msg = refused(
            "[defaults]\nmin_locations = -1\n",
            "defaults.min_locations = -1",
        );
        assert!(msg.contains(">= 0"), "{msg}");
        for copies in [0, -3] {
            let msg = refused(
                &format!(
                    "[[archive_sets]]\nname = \"warm\"\nmin_copies = 2\n\n\
                     [[archive_sets]]\nname = \"cold\"\nmin_copies = {copies}\n"
                ),
                &format!("archive_sets[1] (\"cold\").min_copies = {copies}"),
            );
            assert!(msg.contains(">= 1"), "{msg}");
        }

        // Every problem is listed, not just the first.
        let body = "[defaults]\nmin_copies = 0\nmin_locations = -2\n\n\
                    [[archive_sets]]\nname = \"cold\"\nmin_copies = 0\n";
        let report = crate::policy::lenient_config::check(body, &path);
        for key in [
            "defaults.min_copies = 0",
            "defaults.min_locations = -2",
            "archive_sets[0] (\"cold\").min_copies = 0",
        ] {
            assert!(
                report.problems.iter().any(|p| p.contains(key)),
                "{key}: {:?}",
                report.problems
            );
        }

        // Positive controls: the smallest legitimate values load, and 0
        // places is a real choice (no spread asked for).
        std::fs::write(
            &path,
            "[defaults]\nmin_copies = 1\nmin_locations = 0\n\n\
             [[archive_sets]]\nname = \"cold\"\nmin_copies = 1\n",
        )
        .unwrap();
        let cfg = Config::load(&path).expect("1 copy and 0 places are legitimate floors");
        assert_eq!(cfg.defaults.min_copies, 1);
        assert_eq!(cfg.defaults.min_locations, 0);
        assert_eq!(cfg.archive_sets[0].min_copies, Some(1));
    }

    // ---- issue #222: two [[backends.lto]] entries on one drive ----

    #[test]
    fn config_load_rejects_two_backends_sharing_a_device_tape() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[backends.lto]]\nname = \"a\"\ndevice_tape = \"/dev/null\"\n\
             device_sg = \"/dev/sg0\"\ngeneration = \"LTO-6\"\n\n\
             [[backends.lto]]\nname = \"b\"\ndevice_tape = \"/dev/null\"\n\
             device_sg = \"/dev/sg1\"\ngeneration = \"LTO-6\"\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/dev/null"), "{msg}");
        assert!(msg.contains('a') && msg.contains('b'), "{msg}");
    }

    #[test]
    fn config_load_rejects_two_backends_sharing_a_name() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[backends.lto]]\nname = \"a\"\ndevice_tape = \"/dev/null\"\n\
             device_sg = \"/dev/sg0\"\ngeneration = \"LTO-6\"\n\n\
             [[backends.lto]]\nname = \"a\"\ndevice_tape = \"/dev/zero\"\n\
             device_sg = \"/dev/sg1\"\ngeneration = \"LTO-6\"\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("share name \"a\""), "{msg}");
    }

    #[test]
    fn config_load_accepts_two_backends_on_genuinely_distinct_devices() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[[backends.lto]]\nname = \"a\"\ndevice_tape = \"/dev/null\"\n\
             device_sg = \"/dev/sg0\"\ngeneration = \"LTO-6\"\n\n\
             [[backends.lto]]\nname = \"b\"\ndevice_tape = \"/dev/zero\"\n\
             device_sg = \"/dev/sg1\"\ngeneration = \"LTO-6\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).expect("distinct devices/names must still load");
        assert_eq!(cfg.backends.lto.len(), 2);
    }

    // ---- regression: the shapes the mhvtl harness scripts generate ----

    /// Mirrors `scripts/lifecycle-suite.sh`'s `bootstrap_config` /
    /// `scripts/mhvtl-verify-gate.sh`'s `step_init` python rewrite: a single
    /// `[[backends.lto]]` entry, a bare-integer decimal `capacity_override`,
    /// a non-default `fill_ceiling`/`enospc_buffer`, `slice_size
    /// = "1M"`, and `compaction.utilization_threshold` raised to `0.95`.
    /// None of this issue's new validation may reject the one shape every
    /// mhvtl gate run actually writes to disk.
    #[test]
    fn a_config_matching_the_mhvtl_harness_shape_loads_cleanly() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[tar]\nbinary = \"tar\"\n\n\
             [defaults]\nslice_size = \"1M\"\n\n\
             [compaction]\nutilization_threshold = 0.95\n\n\
             [[backends.lto]]\nname = \"lifecycle\"\ndevice_tape = \"/dev/null\"\n\
             device_sg = \"/dev/null\"\ngeneration = \"LTO-8\"\n\
             capacity_override = \"2748779069440\"\nfill_ceiling = 0.95\n\
             enospc_buffer = \"2G\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).expect("the mhvtl harness's own config shape must load");
        assert_eq!(cfg.backends.lto.len(), 1);
        assert_eq!(cfg.compaction.utilization_threshold, 0.95);
    }

    // ---- 2.6.0: `[paths]`, the two layouts, and the staging default ----
    //
    // ADR-0012 item 372; `docs/design/v2.6-install-plan.md` 3.1 and T1.1.

    /// T1.4 for [`Config::save`]: a config that is there keeps its mode, and
    /// a folder that cannot take a new one is the typed refusal naming it.
    #[test]
    fn save_keeps_the_mode_and_names_a_folder_it_cannot_write() {
        let tmp = TempDir::new().unwrap();
        let folder = tmp.path().join("etc");
        let file = folder.join("config.toml");
        // It makes the folder when it can.
        Config::default().save(&file).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        Config::default().save(&file).unwrap();
        assert_eq!(mode_of(&file), 0o640);

        // A file where the folder should be refuses every account.
        let under_a_file = file.join("sub/config.toml");
        let mut cases = vec![under_a_file];
        if !nix::unistd::geteuid().is_root() {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
            cases.push(folder.join("other.toml"));
        }
        for path in cases {
            match Config::default().save(&path) {
                Err(TapectlError::Layout(LayoutRefusal::ConfigFolderNotWritable {
                    config_file,
                    folder,
                    ..
                })) => {
                    assert_eq!(config_file, path);
                    assert_eq!(folder, path.parent().unwrap());
                }
                other => panic!("{}: {other:?}", path.display()),
            }
        }
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Load `body` as the config at `<tmp>/etc/config.toml`.
    fn load_at_etc(tmp: &TempDir, body: &str) -> Result<Config> {
        let etc = tmp.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        let path = etc.join("config.toml");
        std::fs::write(&path, body).unwrap();
        Config::load(&path)
    }

    /// The table is optional, each of its keys is optional, and a config
    /// without it serializes without it: `init`'s config and every config
    /// written before 2.6.0 are unchanged.
    #[test]
    fn the_paths_table_is_optional_and_so_is_each_key() {
        let tmp = TempDir::new().unwrap();
        let rows: [(&str, Option<PathsConfig>); 5] = [
            ("", None),
            (
                "[paths]\n",
                Some(PathsConfig {
                    state: None,
                    logs: None,
                }),
            ),
            (
                "[paths]\nstate = \"/var/lib/tapectl\"\n",
                Some(PathsConfig {
                    state: Some("/var/lib/tapectl".into()),
                    logs: None,
                }),
            ),
            (
                "[paths]\nlogs = \"/var/log/tapectl\"\n",
                Some(PathsConfig {
                    state: None,
                    logs: Some("/var/log/tapectl".into()),
                }),
            ),
            (
                "[paths]\nstate = \"/var/lib/tapectl\"\nlogs = \"/var/log/tapectl\"\n",
                Some(PathsConfig {
                    state: Some("/var/lib/tapectl".into()),
                    logs: Some("/var/log/tapectl".into()),
                }),
            ),
        ];
        for (body, want) in rows {
            let cfg = load_at_etc(&tmp, body).unwrap_or_else(|e| panic!("{body:?}: {e}"));
            assert_eq!(cfg.paths, want, "{body:?}");
            // What the strict loader reads, the peek reads.
            assert_eq!(
                PathsConfig::peek_text(body, Path::new("/x/config.toml")).unwrap(),
                want,
                "{body:?}"
            );
        }
        let written = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!written.contains("paths"), "{written}");
        // And a table that is there survives a save.
        let cfg = Config {
            paths: Some(PathsConfig {
                state: Some("/var/lib/tapectl".into()),
                logs: None,
            }),
            ..Config::default()
        };
        let path = tmp.path().join("saved.toml");
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().paths, cfg.paths);
    }

    /// `deny_unknown_fields`, as every other table: a typo under `[paths]`
    /// is refused by name, never read as "no such key, so beside the config".
    #[test]
    fn an_unknown_key_under_paths_is_refused() {
        assert_refused_as_unknown("[paths]\nstatee = \"/var/lib/tapectl\"\n", "statee");
        assert_refused_as_unknown("[paths]\ncache = \"/var/cache/tapectl\"\n", "cache");
    }

    /// A relative value is the typed refusal, naming the key and the file,
    /// from the strict loader and from `config check`'s list alike.
    #[test]
    fn a_relative_paths_value_is_refused_naming_the_key_and_the_file() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("etc/config.toml");
        for (body, key, value) in [
            (
                "[paths]\nstate = \"var/lib/tapectl\"\n",
                "state",
                "var/lib/tapectl",
            ),
            ("[paths]\nlogs = \"./logs\"\n", "logs", "./logs"),
            ("[paths]\nstate = \"\"\n", "state", ""),
            (
                "[paths]\nstate = \"/var/lib/tapectl\"\nlogs = \"~/logs\"\n",
                "logs",
                "~/logs",
            ),
        ] {
            let want = LayoutRefusal::RelativePath {
                config_file: file.clone(),
                key,
                value: PathBuf::from(value),
            };
            match load_at_etc(&tmp, body) {
                Err(TapectlError::Layout(refusal)) => assert_eq!(refusal, want, "{body:?}"),
                other => panic!("{body:?}: expected the typed refusal, got {other:?}"),
            }
            assert_eq!(
                PathsConfig::peek(&file),
                Err(want.clone()),
                "{body:?}: the peek refuses what the loader refuses"
            );
            let said = want.to_string();
            assert!(said.contains(&format!("paths.{key}")), "{said}");
            assert!(said.contains(&file.display().to_string()), "{said}");
            // `config check` lists it in the loader's own words.
            let cfg: Config = toml::from_str(body).unwrap();
            assert_eq!(
                cfg.semantic_problems(&file).first(),
                Some(&said),
                "{body:?}"
            );
        }
        // Positive control: the same shape with absolute values loads.
        load_at_etc(&tmp, "[paths]\nstate = \"/s\"\nlogs = \"/l\"\n").unwrap();
    }

    /// The peek returns `[paths]` from a file whose other tables the strict
    /// loader refuses, so a stale key elsewhere cannot hide where the
    /// archive is; and it is `None`, the single folder, for a file that is
    /// not there or has no table.
    #[test]
    fn the_peek_reads_paths_from_a_config_the_strict_loader_refuses() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("config.toml");
        assert_eq!(PathsConfig::peek(&file), Ok(None), "no file");
        std::fs::write(&file, "[logging]\nlevel = \"info\"\n").unwrap();
        assert_eq!(PathsConfig::peek(&file), Ok(None), "no table");

        let body = "[packing]\nmin_free_for_append = \"1G\"\n\n\
                    [paths]\nstate = \"/var/lib/tapectl\"\n\n\
                    [defaults]\nslice_size = \"not a size\"\ncompression = 7\n";
        std::fs::write(&file, body).unwrap();
        assert!(
            Config::load(&file).is_err(),
            "positive control: the strict loader refuses this file"
        );
        assert_eq!(
            PathsConfig::peek(&file),
            Ok(Some(PathsConfig {
                state: Some("/var/lib/tapectl".into()),
                logs: None,
            }))
        );
    }

    /// What the peek refuses, each by its own typed refusal naming the file:
    /// not TOML at all (with the line), a `[paths]` that is not the table of
    /// two paths, a file that cannot be read.
    #[test]
    fn the_peek_refuses_a_config_that_cannot_say_where_the_archive_is() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("config.toml");

        std::fs::write(&file, "[paths]\nstate = \"/s\"\n\nthis is not toml\n").unwrap();
        match PathsConfig::peek(&file) {
            Err(LayoutRefusal::ConfigNotToml { config_file, why }) => {
                assert_eq!(config_file, file);
                assert!(why.starts_with("line 4: "), "{why}");
                assert!(!why.contains('\n'), "one line, no excerpt: {why}");
            }
            other => panic!("expected ConfigNotToml, got {other:?}"),
        }
        std::fs::write(&file, [0xff, 0xfe, b'\n']).unwrap();
        assert!(
            matches!(
                PathsConfig::peek(&file),
                Err(LayoutRefusal::ConfigNotToml { .. })
            ),
            "bytes that are not text are not TOML"
        );

        for body in [
            "paths = \"/var/lib/tapectl\"\n",
            "[paths]\nstate = 3\n",
            "[paths]\nhome = \"/var/lib/tapectl\"\n",
            "[[paths]]\nstate = \"/var/lib/tapectl\"\n",
        ] {
            std::fs::write(&file, body).unwrap();
            match PathsConfig::peek(&file) {
                Err(LayoutRefusal::PathsMalformed { config_file, why }) => {
                    assert_eq!(config_file, file, "{body:?}");
                    assert!(!why.is_empty(), "{body:?}");
                }
                other => panic!("{body:?}: expected PathsMalformed, got {other:?}"),
            }
        }

        // A folder where the file should be: it is there, and unreadable
        // as a file for any account, root included.
        let folder = tmp.path().join("a-folder");
        std::fs::create_dir(&folder).unwrap();
        match PathsConfig::peek(&folder) {
            Err(LayoutRefusal::ConfigUnreadable { config_file, .. }) => {
                assert_eq!(config_file, folder)
            }
            other => panic!("expected ConfigUnreadable, got {other:?}"),
        }
        // Every refusal names the file it is about.
        for refusal in [
            LayoutRefusal::ConfigUnreadable {
                config_file: file.clone(),
                why: "x".into(),
            },
            LayoutRefusal::ConfigNotToml {
                config_file: file.clone(),
                why: "x".into(),
            },
            LayoutRefusal::PathsMalformed {
                config_file: file.clone(),
                why: "x".into(),
            },
        ] {
            let said = TapectlError::from(refusal).to_string();
            assert!(said.contains(&file.display().to_string()), "{said}");
            assert!(said.contains("cannot tell where this archive is"), "{said}");
        }
    }

    /// `new(home)` is what it was, child for child, with the work folder
    /// beside the catalog.
    #[test]
    fn a_single_folder_home_has_every_child_inside_it() {
        let p = TapectlPaths::new(PathBuf::from("/srv/h"));
        assert_eq!(p.home, PathBuf::from("/srv/h"));
        assert_eq!(p.config_file, PathBuf::from("/srv/h/config.toml"));
        assert_eq!(p.db_file, PathBuf::from("/srv/h/tapectl.db"));
        assert_eq!(p.keys_dir, PathBuf::from("/srv/h/keys"));
        assert_eq!(p.stage_reports_dir, PathBuf::from("/srv/h/stage-reports"));
        assert_eq!(p.logs_dir, PathBuf::from("/srv/h/logs"));
        assert_eq!(p.work_dir, PathBuf::from("/srv/h/tmp"));
        assert_eq!(p.default_staging_dir(), PathBuf::from("/srv/h/staging"));
        // Nothing is made absolute: a relative home stays relative.
        let rel = TapectlPaths::new(PathBuf::from("h"));
        assert_eq!(rel.work_dir, PathBuf::from("h/tmp"));
    }

    /// The split layout: `home` is the state folder; the config stays where
    /// it is; the logs go where `logs` says, else under the state; and the
    /// catalog, keys, stage reports, work folder and default staging are the
    /// state folder's children whatever the table says.
    #[test]
    fn a_layout_places_the_state_and_the_logs_and_nothing_else() {
        let config = PathBuf::from("/etc/tapectl/config.toml");
        // (state, logs) as written, then the state folder and the logs expected.
        let rows: [(Option<&str>, Option<&str>, &str, &str); 4] = [
            (None, None, "/etc/tapectl", "/etc/tapectl/logs"),
            (
                Some("/var/lib/tapectl"),
                None,
                "/var/lib/tapectl",
                "/var/lib/tapectl/logs",
            ),
            (
                None,
                Some("/var/log/tapectl"),
                "/etc/tapectl",
                "/var/log/tapectl",
            ),
            (
                Some("/var/lib/tapectl"),
                Some("/var/log/tapectl"),
                "/var/lib/tapectl",
                "/var/log/tapectl",
            ),
        ];
        for (state, logs, want_state, want_logs) in rows {
            let layout = PathsConfig {
                state: state.map(PathBuf::from),
                logs: logs.map(PathBuf::from),
            };
            let p = TapectlPaths::with_layout(config.clone(), &layout);
            let state_dir = PathBuf::from(want_state);
            assert_eq!(p.home, state_dir, "{layout:?}");
            assert_eq!(p.config_file, config, "{layout:?}");
            assert_eq!(p.logs_dir, PathBuf::from(want_logs), "{layout:?}");
            assert_eq!(p.db_file, state_dir.join("tapectl.db"), "{layout:?}");
            assert_eq!(p.keys_dir, state_dir.join("keys"), "{layout:?}");
            assert_eq!(
                p.stage_reports_dir,
                state_dir.join("stage-reports"),
                "{layout:?}"
            );
            assert_eq!(p.work_dir, state_dir.join("tmp"), "{layout:?}");
            assert_eq!(
                p.default_staging_dir(),
                state_dir.join("staging"),
                "{layout:?}"
            );
        }
        // An empty table beside a config.toml is the single folder exactly.
        let empty =
            TapectlPaths::with_layout(PathBuf::from("/srv/h/config.toml"), &PathsConfig::default());
        let single = TapectlPaths::new(PathBuf::from("/srv/h"));
        assert_eq!(format!("{empty:?}"), format!("{single:?}"));
        // A bare file name has `.` for its folder, never the empty path.
        let bare = TapectlPaths::with_layout(PathBuf::from("alt.toml"), &PathsConfig::default());
        assert_eq!(bare.home, PathBuf::from("."));
        assert_eq!(bare.config_file, PathBuf::from("alt.toml"));
    }

    /// R3 risks 11 and 12: a config that omits `[staging] directory` stages
    /// under ITS state folder, not under `$HOME/.tapectl`, which the first
    /// stage would create and which then outranks the system config for
    /// that account. A config in `~/.tapectl` gets what it always got.
    #[test]
    fn the_staging_default_follows_the_config_s_own_state_folder() {
        let tmp = TempDir::new().unwrap();
        let etc = tmp.path().join("etc");
        let home_default = default_staging_dir();

        // Beside the config when nothing says otherwise.
        let cfg = load_at_etc(&tmp, "[staging]\njobs = 2\n").unwrap();
        assert_eq!(cfg.staging.directory, etc.join("staging").to_str().unwrap());
        assert_eq!(cfg.staging.jobs, 2);
        let cfg = load_at_etc(&tmp, "").unwrap();
        assert_eq!(cfg.staging.directory, etc.join("staging").to_str().unwrap());
        assert_ne!(
            cfg.staging.directory, home_default,
            "positive control: this config is not in ~/.tapectl"
        );

        // Under the state folder when `[paths] state` names one.
        let cfg = load_at_etc(&tmp, "[paths]\nstate = \"/var/lib/tapectl\"\n").unwrap();
        assert_eq!(cfg.staging.directory, "/var/lib/tapectl/staging");
        // `logs` alone moves nothing but the logs.
        let cfg = load_at_etc(&tmp, "[paths]\nlogs = \"/var/log/tapectl\"\n").unwrap();
        assert_eq!(cfg.staging.directory, etc.join("staging").to_str().unwrap());

        // A key that is written wins, in any of TOML's spellings.
        for body in [
            "[staging]\ndirectory = \"/srv/staging\"\n",
            "staging.directory = \"/srv/staging\"\n",
            "staging = { directory = \"/srv/staging\" }\n",
            "[paths]\nstate = \"/var/lib/tapectl\"\n\n[staging]\ndirectory = \"/srv/staging\"\n",
        ] {
            let cfg = load_at_etc(&tmp, body).unwrap();
            assert_eq!(cfg.staging.directory, "/srv/staging", "{body:?}");
        }

        // The config of the default home: exactly the serde default, as
        // before 2.6.0, and a config built in memory still carries it.
        let in_default_home = default_home().join("config.toml");
        let cfg = Config::from_text("", &in_default_home).unwrap();
        assert_eq!(cfg.staging.directory, home_default);
        assert_eq!(Config::default().staging.directory, home_default);
    }

    /// `--home DIR --config FILE` (the plan's section 15): a staging folder
    /// the file does not name is DIR's, not the file's folder's. A written
    /// one wins, and everywhere else the archive's own default is what the
    /// loader gave.
    #[test]
    fn the_staging_default_is_the_named_home_s_under_home_and_config() {
        let tmp = TempDir::new().unwrap();
        let etc = tmp.path().join("etc");
        let home = tmp.path().join("home");
        let mut named = TapectlPaths::new(home.clone());
        named.config_file = etc.join("config.toml");

        for body in ["", "[paths]\nlogs = \"/var/log/tapectl\"\n"] {
            let cfg = load_at_etc(&tmp, body).unwrap();
            assert_eq!(cfg.staging.directory, etc.join("staging").to_str().unwrap());
            let cfg = cfg.settle_on(&named);
            assert_eq!(
                cfg.staging.directory,
                home.join("staging").to_str().unwrap()
            );
        }
        let cfg = load_at_etc(&tmp, "[staging]\ndirectory = \"/srv/staging\"\n").unwrap();
        assert_eq!(
            cfg.settle_on(&named).staging.directory,
            "/srv/staging",
            "a key that is written wins"
        );
        let cfg = load_at_etc(&tmp, "[paths]\nstate = \"/var/lib/tapectl\"\n").unwrap();
        let layout = cfg.paths.clone().unwrap();
        let split = TapectlPaths::with_layout(etc.join("config.toml"), &layout);
        assert_eq!(
            cfg.settle_on(&split).staging.directory,
            "/var/lib/tapectl/staging"
        );
    }

    /// R3 risk 4: the directory work acts on the state folder, its children
    /// and the logs, wherever the layout put them, and never on the folder
    /// that holds the config, with or without an `[ops] group`.
    #[test]
    fn preparing_a_split_layout_never_touches_the_config_s_folder() {
        let tmp = TempDir::new().unwrap();
        let etc = tmp.path().join("etc");
        let state = tmp.path().join("state");
        let logs = tmp.path().join("log");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let config = etc.join("config.toml");
        let beside = etc.join("home");
        std::fs::write(&config, "").unwrap();
        std::fs::write(&beside, "/x\n").unwrap();
        for (p, m) in [(&etc, 0o755), (&config, 0o644), (&beside, 0o644)] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        }
        let paths = TapectlPaths::with_layout(
            config.clone(),
            &PathsConfig {
                state: Some(state.clone()),
                logs: Some(logs.clone()),
            },
        );
        let group = nix::unistd::Group::from_gid(nix::unistd::getegid())
            .unwrap()
            .unwrap()
            .name;
        for ops in [None, Some(group.as_str())] {
            paths.ensure_dirs_shared(ops).unwrap();
            assert_eq!(mode_of(&etc), 0o755, "{ops:?}: the config's folder");
            assert_eq!(mode_of(&config), 0o644, "{ops:?}: the config");
            assert_eq!(mode_of(&beside), 0o644, "{ops:?}: a file beside the config");
            assert!(!etc.join("tmp").exists() && !etc.join("locks").exists());
            for dir in [
                &state.join("keys"),
                &state.join("tmp"),
                &state.join("locks"),
            ] {
                assert_eq!(mode_of(dir), 0o700, "{ops:?}: {}", dir.display());
            }
            assert!(logs.is_dir(), "{ops:?}: the logs are where the layout says");
            assert!(!state.join("logs").exists(), "{ops:?}");
        }
    }

    /// A split layout in `tmp`: `etc/config.toml`, `state/`, `log/`, the
    /// first two made.
    fn split(tmp: &TempDir) -> TapectlPaths {
        let etc = tmp.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(tmp.path().join("state")).unwrap();
        std::fs::write(etc.join("config.toml"), "").unwrap();
        TapectlPaths::with_layout(
            etc.join("config.toml"),
            &PathsConfig {
                state: Some(tmp.path().join("state")),
                logs: Some(tmp.path().join("log")),
            },
        )
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn full_mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn own_group() -> String {
        nix::unistd::Group::from_gid(nix::unistd::getegid())
            .unwrap()
            .unwrap()
            .name
    }

    /// Plan 3.2: a split layout's state folder is 0700 with or without an
    /// `[ops] group`, and only the logs folder is the group's. What a hand
    /// put in the state folder keeps its mode: nobody can reach it there.
    #[test]
    fn a_split_layout_s_state_is_private_and_its_logs_are_the_group_s() {
        use std::os::unix::fs::MetadataExt;
        let tmp = TempDir::new().unwrap();
        let paths = split(&tmp);
        let by_hand = paths.home.join("notes");
        std::fs::write(&by_hand, "x").unwrap();
        set_mode(&by_hand, 0o644);
        let group = own_group();
        for (ops, logs) in [
            (None, 0o700),
            (Some(group.as_str()), 0o2750),
            (Some("no-such-group-of-tapectl-s-tests"), 0o700),
            (None, 0o700),
        ] {
            for dir in [&paths.home, &paths.keys_dir, &paths.work_dir] {
                std::fs::create_dir_all(dir).unwrap();
                set_mode(dir, 0o755);
            }
            paths.ensure_dirs_shared(ops).unwrap();
            for dir in [
                &paths.home,
                &paths.keys_dir,
                &paths.stage_reports_dir,
                &paths.home.join("locks"),
                &paths.work_dir,
            ] {
                assert_eq!(full_mode(dir), 0o700, "{ops:?}: {}", dir.display());
            }
            assert_eq!(full_mode(&paths.logs_dir), logs, "{ops:?}");
            assert_eq!(mode_of(&by_hand), 0o644, "{ops:?}");
        }
        assert_eq!(
            std::fs::metadata(&paths.logs_dir).unwrap().gid(),
            nix::unistd::getegid().as_raw()
        );
        // Positive control: a single folder with the same group is 0710.
        let single = TapectlPaths::new(tmp.path().join("one"));
        single.ensure_dirs_shared(Some(&group)).unwrap();
        assert_eq!(full_mode(&single.home), 0o710);
    }

    /// Logs in the state folder (`[paths]` with `state` alone, or `logs`
    /// naming a place in it) open nothing to the group; and `logs` alone,
    /// which leaves the state beside the config, leaves that folder's own
    /// mode as it is.
    #[test]
    fn the_two_half_split_layouts_open_nothing_and_leave_the_config_s_folder() {
        let tmp = TempDir::new().unwrap();
        let etc = tmp.path().join("etc");
        let state = tmp.path().join("state");
        for d in [&etc, &state] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(etc.join("config.toml"), "").unwrap();
        let at = |state: Option<&Path>, logs: Option<&Path>| {
            TapectlPaths::with_layout(
                etc.join("config.toml"),
                &PathsConfig {
                    state: state.map(Path::to_path_buf),
                    logs: logs.map(Path::to_path_buf),
                },
            )
        };
        let group = own_group();

        for logs in [None, Some(state.as_path())] {
            let paths = at(Some(&state), logs);
            assert!(paths.is_split() && paths.logs_in_state_folder(), "{logs:?}");
            paths.ensure_dirs_shared(Some(&group)).unwrap();
            assert_eq!(full_mode(&state), 0o700, "{logs:?}");
            assert_eq!(full_mode(&paths.logs_dir), 0o700, "{logs:?}");
        }

        let paths = at(None, Some(&tmp.path().join("log")));
        assert!(paths.is_split() && !paths.logs_in_state_folder());
        set_mode(&etc, 0o750);
        paths.ensure_dirs_shared(Some(&group)).unwrap();
        assert_eq!(full_mode(&etc), 0o750, "the config's folder");
        assert_eq!(full_mode(&etc.join("keys")), 0o700);
        assert_eq!(full_mode(&paths.logs_dir), 0o2750);
    }

    /// Plan 3.3: a state folder that is not there is the typed refusal and
    /// is not made, by the last code that could make it. A logs folder that
    /// cannot be made stops nothing.
    #[test]
    fn a_split_layout_never_makes_its_state_folder() {
        let tmp = TempDir::new().unwrap();
        let paths = split(&tmp);
        std::fs::remove_dir(&paths.home).unwrap();
        let refused = || match paths.ensure_dirs() {
            Err(TapectlError::Layout(refusal)) => refusal,
            other => panic!("{other:?}"),
        };
        assert!(matches!(refused(), LayoutRefusal::StateMissing { .. }));
        assert!(!paths.home.exists() && !paths.logs_dir.exists());
        std::fs::write(&paths.home, "").unwrap();
        assert!(matches!(refused(), LayoutRefusal::StateNotAFolder { .. }));
        std::fs::remove_file(&paths.home).unwrap();

        // Positive control, with a logs folder whose parent is not there.
        std::fs::create_dir(&paths.home).unwrap();
        let far = TapectlPaths::with_layout(
            paths.config_file.clone(),
            &PathsConfig {
                state: Some(paths.home.clone()),
                logs: Some(tmp.path().join("unmounted/log")),
            },
        );
        far.ensure_dirs().unwrap();
        assert!(far.keys_dir.is_dir() && !tmp.path().join("unmounted").exists());
    }

    /// Which archives are split, and what a message calls the keys folder:
    /// `--home DIR --config FILE` with no table, and a table that puts
    /// everything where it was, are single folders.
    #[test]
    fn only_a_table_that_moves_something_splits_the_layout() {
        let config = PathBuf::from("/srv/h/config.toml");
        let at = |state: Option<&str>, logs: Option<&str>| {
            TapectlPaths::with_layout(
                config.clone(),
                &PathsConfig {
                    state: state.map(PathBuf::from),
                    logs: logs.map(PathBuf::from),
                },
            )
        };
        let mut elsewhere = TapectlPaths::new("/srv/other".into());
        elsewhere.config_file = config.clone();
        for single in [
            TapectlPaths::new("/srv/h".into()),
            elsewhere,
            at(None, None),
            at(Some("/srv/h"), Some("/srv/h/logs")),
        ] {
            assert!(!single.is_split(), "{single:?}");
            assert_eq!(single.keys_shown(), "keys");
            single.require_state_folder().unwrap();
        }
        for split in [
            at(Some("/var/lib/t"), None),
            at(None, Some("/var/log/t")),
            at(Some("/var/lib/t"), Some("/var/log/t")),
        ] {
            assert!(split.is_split(), "{split:?}");
            assert_eq!(split.keys_shown(), split.keys_dir.display().to_string());
        }
    }
}
