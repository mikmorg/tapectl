//! Every fixed place of a system install, from one root prefix
//! (`docs/design/v2.6-install-plan.md` 3.2 and 3.5; the contract is 6.1).
//!
//! **Side: both.** The operator's process uses these to name what it asks
//! root and the service user for; the service user's process
//! ([`super::service`]) uses them to find the files it reports on. Nothing
//! here reads or writes a file: every method only builds a path.
//!
//! No step spells `/etc/tapectl`, `/var/lib/tapectl` or a unit's name: it
//! asks a [`SystemPlaces`], so a test can stand a temporary folder in for
//! `/`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The service user: the account every archive action runs as (plan 3.4).
/// The package makes it; setup never does.
pub const SERVICE_USER: &str = "tapectl";

/// The service user's own group, the owner group of the state folder.
pub const SERVICE_GROUP: &str = "tapectl";

/// The operators' group: its members read `/etc/tapectl/config.toml` and the
/// session logs, and may be given the right to run tapectl as the service
/// user (plan 3.4).
pub const OPS_GROUP: &str = "tapectl-ops";

/// The environment variable [`SystemPlaces::from_env`] reads.
pub const SYSTEM_ROOT_ENV: &str = "TAPECTL_SYSTEM_ROOT";

/// One of the three scheduled jobs the package installs, each a service and
/// its timer (plan 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Unit {
    /// The policy audit.
    Audit,
    /// The daily catalog backup.
    Backup,
    /// The drive's health poll: the only one that reaches `/dev/sg*`.
    DrivePoll,
}

impl Unit {
    /// The three, in the order setup names them.
    pub const ALL: [Unit; 3] = [Unit::Audit, Unit::Backup, Unit::DrivePoll];

    /// The unit's name without a suffix: `tapectl-audit`, `tapectl-backup`,
    /// `tapectl-drive-poll`.
    pub const fn name(self) -> &'static str {
        match self {
            Unit::Audit => "tapectl-audit",
            Unit::Backup => "tapectl-backup",
            Unit::DrivePoll => "tapectl-drive-poll",
        }
    }

    /// The service's unit name, e.g. `tapectl-audit.service`.
    pub fn service(self) -> String {
        format!("{}.service", self.name())
    }

    /// The timer's unit name, e.g. `tapectl-audit.timer`: the one setup
    /// enables (the services carry no `[Install]` section, plan 3.5).
    pub fn timer(self) -> String {
        format!("{}.timer", self.name())
    }
}

/// A [`SYSTEM_ROOT_ENV`] value that is not an absolute path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{SYSTEM_ROOT_ENV} is '{value}', which is not an absolute path: it is a test seam that stands \
     a folder in for /, so it starts with / (unset it on a real host)"
)]
pub struct RootNotAbsolute {
    /// The value as it was given.
    pub value: String,
}

/// Where a system install keeps each of its files.
///
/// Every path is the plan's fixed path under one root prefix, which is `/` on
/// a host ([`SystemPlaces::host`]) and a temporary folder in a test
/// ([`SystemPlaces::under`]). The methods named `default_*` are the folders a
/// host may place elsewhere through its answers (`--state`, `--logs`,
/// `--backup-dir`): a step uses the resolved answer, and only the answers'
/// defaults come from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPlaces {
    root: PathBuf,
}

impl SystemPlaces {
    /// A real host's places: the prefix is empty, so every path is the
    /// plan's own (`/etc/tapectl/config.toml`).
    pub fn host() -> SystemPlaces {
        SystemPlaces {
            root: PathBuf::from("/"),
        }
    }

    /// The places under `root`, a folder that stands in for `/`
    /// (`<root>/etc/tapectl/config.toml`). For tests.
    pub fn under(root: impl Into<PathBuf>) -> SystemPlaces {
        SystemPlaces { root: root.into() }
    }

    /// The places for this process: under `TAPECTL_SYSTEM_ROOT` when it is
    /// set and not empty, else a real host's.
    ///
    /// `TAPECTL_SYSTEM_ROOT` is a **test seam**, not a setting: it lets a
    /// test run the whole of `setup --system` against a temporary folder, and
    /// no document for users names it. This is the only function in
    /// `setup::system` that reads the environment; everything else is handed
    /// its `SystemPlaces`.
    pub fn from_env() -> Result<SystemPlaces, RootNotAbsolute> {
        SystemPlaces::from_root_var(std::env::var_os(SYSTEM_ROOT_ENV).as_deref())
    }

    /// [`SystemPlaces::from_env`]'s rule, on a value a test can give: unset
    /// or empty is a real host, an absolute path is that prefix, anything
    /// else is refused.
    pub fn from_root_var(value: Option<&OsStr>) -> Result<SystemPlaces, RootNotAbsolute> {
        match value {
            None => Ok(SystemPlaces::host()),
            Some(v) if v.is_empty() => Ok(SystemPlaces::host()),
            Some(v) if Path::new(v).is_absolute() => Ok(SystemPlaces::under(v)),
            Some(v) => Err(RootNotAbsolute {
                value: v.to_string_lossy().into_owned(),
            }),
        }
    }

    /// The root prefix: `/` on a host.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `path` (the plan's absolute path, without its leading `/`) under the
    /// root prefix.
    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    // ── /etc ─────────────────────────────────────────────────────────────

    /// `/etc/tapectl`: the config file's folder, the service user's, group
    /// `tapectl-ops`, 2750. The package makes it.
    pub fn config_dir(&self) -> PathBuf {
        self.at("etc/tapectl")
    }

    /// `/etc/tapectl/config.toml`, 0640. Its `[paths]` table says where the
    /// state and the logs are (plan 3.1). Setup writes it, as the service
    /// user.
    pub fn config_file(&self) -> PathBuf {
        self.at("etc/tapectl/config.toml")
    }

    /// `/etc/tapectl/upgrade-pending`: the mark the package's `preinst`
    /// leaves at an upgrade (one line: the old version, the new, the time),
    /// which `setup --system` removes when it has finished the upgrade
    /// (plan 7.1).
    pub fn upgrade_pending(&self) -> PathBuf {
        self.at("etc/tapectl/upgrade-pending")
    }

    /// `/etc/tapectl/home`: the pointer `first-run.sh` left to its archive.
    /// 2.6.0 does not read it; setup's step 1 names it and removes it after
    /// a yes (plan 5.2).
    pub fn old_pointer(&self) -> PathBuf {
        self.at("etc/tapectl/home")
    }

    /// `/etc/tapectl/allow-downgrade`: the mark root makes by hand to let an
    /// older package in (the rollback of plan 7.1); the package removes it.
    pub fn allow_downgrade(&self) -> PathBuf {
        self.at("etc/tapectl/allow-downgrade")
    }

    /// `/etc/default/tapectl`: the host values the units and `tapectl-op`
    /// read (plan 3.5), root's, 0644. Setup writes it.
    pub fn defaults_file(&self) -> PathBuf {
        self.at("etc/default/tapectl")
    }

    /// `/etc/sudoers.d/tapectl-ops`: the operators' right to run tapectl as
    /// the service user, root's, 0440; installed only when the host says yes
    /// (plan 3.4).
    pub fn sudoers_file(&self) -> PathBuf {
        self.at("etc/sudoers.d/tapectl-ops")
    }

    /// `/etc/systemd/system/tapectl-<name>.service.d`: the folder of the
    /// host's drop-ins for `unit`'s service. A person's own drop-ins live
    /// here too and are never touched.
    pub fn unit_dropin_dir(&self, unit: Unit) -> PathBuf {
        self.at(&format!("etc/systemd/system/{}.d", unit.service()))
    }

    /// `/etc/systemd/system/tapectl-<name>.service.d/10-paths.conf`: the one
    /// drop-in setup generates for `unit`, with `ReadWritePaths=` and
    /// `RequiresMountsFor=` for this host's folders (plan 3.5).
    pub fn unit_dropin(&self, unit: Unit) -> PathBuf {
        self.unit_dropin_dir(unit).join("10-paths.conf")
    }

    // ── /var ─────────────────────────────────────────────────────────────

    /// `/var/lib/tapectl`: the default state folder (the catalog, `keys/`,
    /// `stage-reports/`, `locks/`, `tmp/`) and the service user's home, 0700.
    /// A host names its own with `--state`.
    pub fn default_state_dir(&self) -> PathBuf {
        self.at("var/lib/tapectl")
    }

    /// `/var/log/tapectl`: the default folder of the session logs, group
    /// `tapectl-ops`, 2750. A host names its own with `--logs`.
    pub fn default_logs_dir(&self) -> PathBuf {
        self.at("var/log/tapectl")
    }

    /// `/var/log/tapectl/setup.log`: what every run of `setup --system`
    /// printed and ran. Always in the package's folder, wherever `[paths]
    /// logs` points: a fresh host has no `[paths]` until step 3, and a run
    /// refused before that is recorded too (the guarantees ledger's G20).
    pub fn setup_log(&self) -> PathBuf {
        self.default_logs_dir().join("setup.log")
    }

    /// `/var/cache/tapectl`: the service user's, group `tapectl-ops`, 2750.
    /// Nothing sensitive is kept here (plan 3.1).
    pub fn cache_dir(&self) -> PathBuf {
        self.at("var/cache/tapectl")
    }

    /// `/var/cache/tapectl/heir-kit`: where the Heir Kit's files are written
    /// unless `--kit-out` names another folder.
    pub fn heir_kit_dir(&self) -> PathBuf {
        self.at("var/cache/tapectl/heir-kit")
    }

    /// `/var/cache/tapectl/rehearsal`: the rehearsal's throwaway homes,
    /// unless the host names another work folder.
    pub fn rehearsal_work_dir(&self) -> PathBuf {
        self.at("var/cache/tapectl/rehearsal")
    }

    /// `/var/backups/tapectl`: the default folder of the daily catalog
    /// copies, the service user's, 0700. A host names its own with
    /// `--backup-dir`.
    pub fn default_backup_dir(&self) -> PathBuf {
        self.at("var/backups/tapectl")
    }

    // ── /usr ─────────────────────────────────────────────────────────────

    /// `/usr/bin/tapectl`: the program every archive action runs.
    pub fn program(&self) -> PathBuf {
        self.at("usr/bin/tapectl")
    }

    /// `/usr/bin/tapectl-op`: the operator's wrapper.
    pub fn wrapper(&self) -> PathBuf {
        self.at("usr/bin/tapectl-op")
    }

    /// `/usr/lib/tapectl`: the package's own folder (the scheduled wrappers,
    /// the rehearsal suite, the pinned `age` and `age-keygen`).
    pub fn lib_dir(&self) -> PathBuf {
        self.at("usr/lib/tapectl")
    }

    /// `/usr/lib/tapectl/age`: the pinned `age` the package carries
    /// (plan 4.3).
    pub fn age(&self) -> PathBuf {
        self.at("usr/lib/tapectl/age")
    }

    /// `/usr/lib/tapectl/age-keygen`: the pinned `age-keygen` beside it.
    pub fn age_keygen(&self) -> PathBuf {
        self.at("usr/lib/tapectl/age-keygen")
    }

    /// `/usr/lib/tapectl/rehearsal`: the rehearsal suite and the helpers it
    /// sources (plan 8).
    pub fn rehearsal_suite_dir(&self) -> PathBuf {
        self.at("usr/lib/tapectl/rehearsal")
    }

    /// `/usr/lib/systemd/system`: where the package's units are.
    pub fn packaged_unit_dir(&self) -> PathBuf {
        self.at("usr/lib/systemd/system")
    }

    /// `/usr/lib/systemd/system/tapectl-<name>.service`: `unit`'s packaged
    /// service file. Never edited (ADR-0012 item 191).
    pub fn packaged_service(&self, unit: Unit) -> PathBuf {
        self.packaged_unit_dir().join(unit.service())
    }

    /// `/usr/lib/systemd/system/tapectl-<name>.timer`: `unit`'s packaged
    /// timer file.
    pub fn packaged_timer(&self, unit: Unit) -> PathBuf {
        self.packaged_unit_dir().join(unit.timer())
    }

    /// `/usr/lib/tmpfiles.d/tapectl.conf`: the package's tmpfiles line for
    /// [`SystemPlaces::run_dir`].
    pub fn tmpfiles_conf(&self) -> PathBuf {
        self.at("usr/lib/tmpfiles.d/tapectl.conf")
    }

    /// `/usr/share/doc/tapectl`: the package's documents.
    pub fn doc_dir(&self) -> PathBuf {
        self.at("usr/share/doc/tapectl")
    }

    /// `/usr/share/tapectl`: what the program and its printed commands need.
    /// Not under `share/doc`, which a minimal Ubuntu does not install.
    pub fn share_dir(&self) -> PathBuf {
        self.at("usr/share/tapectl")
    }

    /// `/usr/share/tapectl/releases`: each release's notes, whose
    /// "Upgrading" sections an upgrade shows (plan 7.1).
    pub fn release_notes_dir(&self) -> PathBuf {
        self.at("usr/share/tapectl/releases")
    }

    // ── /run ─────────────────────────────────────────────────────────────

    /// `/run/tapectl`: the rehearsal's tape lock's folder, the service
    /// user's, 0700 (plan 3.4).
    pub fn run_dir(&self) -> PathBuf {
        self.at("run/tapectl")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every place, with the plan's own path for it.
    fn table(p: &SystemPlaces) -> Vec<(PathBuf, &'static str)> {
        vec![
            (p.config_dir(), "/etc/tapectl"),
            (p.config_file(), "/etc/tapectl/config.toml"),
            (p.upgrade_pending(), "/etc/tapectl/upgrade-pending"),
            (p.old_pointer(), "/etc/tapectl/home"),
            (p.allow_downgrade(), "/etc/tapectl/allow-downgrade"),
            (p.setup_log(), "/var/log/tapectl/setup.log"),
            (p.defaults_file(), "/etc/default/tapectl"),
            (p.sudoers_file(), "/etc/sudoers.d/tapectl-ops"),
            (
                p.unit_dropin_dir(Unit::Audit),
                "/etc/systemd/system/tapectl-audit.service.d",
            ),
            (
                p.unit_dropin(Unit::Audit),
                "/etc/systemd/system/tapectl-audit.service.d/10-paths.conf",
            ),
            (
                p.unit_dropin(Unit::Backup),
                "/etc/systemd/system/tapectl-backup.service.d/10-paths.conf",
            ),
            (
                p.unit_dropin(Unit::DrivePoll),
                "/etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf",
            ),
            (p.default_state_dir(), "/var/lib/tapectl"),
            (p.default_logs_dir(), "/var/log/tapectl"),
            (p.cache_dir(), "/var/cache/tapectl"),
            (p.heir_kit_dir(), "/var/cache/tapectl/heir-kit"),
            (p.rehearsal_work_dir(), "/var/cache/tapectl/rehearsal"),
            (p.default_backup_dir(), "/var/backups/tapectl"),
            (p.program(), "/usr/bin/tapectl"),
            (p.wrapper(), "/usr/bin/tapectl-op"),
            (p.lib_dir(), "/usr/lib/tapectl"),
            (p.age(), "/usr/lib/tapectl/age"),
            (p.age_keygen(), "/usr/lib/tapectl/age-keygen"),
            (p.rehearsal_suite_dir(), "/usr/lib/tapectl/rehearsal"),
            (p.packaged_unit_dir(), "/usr/lib/systemd/system"),
            (
                p.packaged_service(Unit::Backup),
                "/usr/lib/systemd/system/tapectl-backup.service",
            ),
            (
                p.packaged_timer(Unit::DrivePoll),
                "/usr/lib/systemd/system/tapectl-drive-poll.timer",
            ),
            (p.tmpfiles_conf(), "/usr/lib/tmpfiles.d/tapectl.conf"),
            (p.doc_dir(), "/usr/share/doc/tapectl"),
            (p.share_dir(), "/usr/share/tapectl"),
            (p.release_notes_dir(), "/usr/share/tapectl/releases"),
            (p.run_dir(), "/run/tapectl"),
        ]
    }

    #[test]
    fn a_host_has_the_plans_own_paths() {
        let p = SystemPlaces::host();
        assert_eq!(p.root(), Path::new("/"));
        for (got, want) in table(&p) {
            assert_eq!(got, Path::new(want));
        }
    }

    #[test]
    fn a_prefix_stands_in_for_the_root_in_every_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = SystemPlaces::under(tmp.path());
        let rows = table(&p);
        assert!(rows.len() > 20, "positive control: the table has its rows");
        for (got, want) in rows {
            assert_eq!(got, tmp.path().join(want.trim_start_matches('/')));
            assert!(
                got.starts_with(tmp.path()),
                "{} is under the prefix",
                got.display()
            );
        }
    }

    #[test]
    fn the_root_variable_is_a_host_when_unset_or_empty_and_a_prefix_when_absolute() {
        assert_eq!(
            SystemPlaces::from_root_var(None).unwrap(),
            SystemPlaces::host()
        );
        assert_eq!(
            SystemPlaces::from_root_var(Some(OsStr::new(""))).unwrap(),
            SystemPlaces::host()
        );
        let under = SystemPlaces::from_root_var(Some(OsStr::new("/tmp/stand-in"))).unwrap();
        assert_eq!(
            under.config_file(),
            Path::new("/tmp/stand-in/etc/tapectl/config.toml")
        );
        // A trailing slash changes nothing.
        let slash = SystemPlaces::from_root_var(Some(OsStr::new("/tmp/stand-in/"))).unwrap();
        assert_eq!(slash.config_file(), under.config_file());
    }

    #[test]
    fn a_relative_root_is_refused_with_its_value() {
        let err = SystemPlaces::from_root_var(Some(OsStr::new("stand-in"))).unwrap_err();
        assert_eq!(
            err,
            RootNotAbsolute {
                value: "stand-in".to_string()
            }
        );
    }

    #[test]
    fn the_accounts_and_the_three_units_are_named_once() {
        assert_eq!(SERVICE_USER, "tapectl");
        assert_eq!(SERVICE_GROUP, "tapectl");
        assert_eq!(OPS_GROUP, "tapectl-ops");
        let names: Vec<&str> = Unit::ALL.iter().map(|u| u.name()).collect();
        assert_eq!(
            names,
            ["tapectl-audit", "tapectl-backup", "tapectl-drive-poll"]
        );
        assert_eq!(Unit::Audit.service(), "tapectl-audit.service");
        assert_eq!(Unit::DrivePoll.timer(), "tapectl-drive-poll.timer");
    }
}
