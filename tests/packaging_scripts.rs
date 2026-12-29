//! The package's maintainer scripts, `packaging/debian/`, run for real against
//! a temporary root (docs/design/v2.6-install-plan.md 4.2 and 7.1, task T2.2).
//!
//! `TAPECTL_PKG_ROOT` puts every path a script reads or writes under the root,
//! and every tool comes from a `PATH` of two folders: stubs that keep their
//! state in files (accounts, unit states, the old program's answer), and links
//! to the few real tools a script may use, so one that starts to need another
//! fails here. Each call a stub gets is one line of `calls`.
//!
//! No root, no network, nothing under the real `/etc` or `/var`.

#[path = "common/stub.rs"]
mod stub;

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const SCRIPTS: [&str; 4] = ["preinst", "postinst", "prerm", "postrm"];
const TIMERS: [&str; 3] = [
    "tapectl-audit.timer",
    "tapectl-backup.timer",
    "tapectl-drive-poll.timer",
];
const SERVICES: [&str; 3] = [
    "tapectl-audit.service",
    "tapectl-backup.service",
    "tapectl-drive-poll.service",
];
/// The real tools the four scripts use: coreutils, sed and flock, which every system
/// has when a maintainer script runs.
const TOOLS: [&str; 21] = [
    "cat", "chmod", "cut", "date", "dirname", "env", "flock", "head", "id", "ln", "mkdir",
    "mktemp", "mv", "rm", "rmdir", "sed", "sort", "stat", "tail", "tr", "true",
];
/// What the old program says when no write session is interrupted.
const CLEAN: &str = "{\n  \"home\": \"/x\",\n  \"interrupted\": [],\n  \"sessions\": []\n}\n";

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

#[derive(Debug)]
struct Run {
    code: i32,
    out: String,
    err: String,
}

struct Host {
    dir: TempDir,
}

impl Host {
    /// A host with systemd running, a group `tape`, and nothing of tapectl.
    fn new() -> Host {
        let h = Host {
            dir: TempDir::new().unwrap(),
        };
        for d in [
            "root/etc",
            "root/var/lib",
            "root/run/systemd/system",
            "root/proc",
            "state/active",
            "state/enabled",
            "stubs",
            "tools",
        ] {
            std::fs::create_dir_all(h.dir.path().join(d)).unwrap();
        }
        for t in TOOLS {
            let real = on_path(t).unwrap_or_else(|| panic!("no {t} on PATH"));
            std::os::unix::fs::symlink(real, h.dir.path().join("tools").join(t)).unwrap();
        }
        h.state("passwd", "root:x:0:0::/root:/bin/sh\n");
        h.state("group", "root:x:0:\ntape:x:26:alice\n");
        h.state("status", CLEAN);
        h.state("status.rc", "0");
        h.stub(
            "getent",
            r#"grep_db() { while IFS= read -r l; do case $l in "$1":*) echo "$l"; exit 0 ;; esac; done <"$S/$2"; exit 2; }
grep_db "$2" "$1""#,
        );
        h.stub(
            "groupadd",
            r#"for n; do :; done; echo "$n:x:900:" >>"$S/group""#,
        );
        h.stub(
            "useradd",
            r#"for n; do :; done; echo "$n:x:$(id -u):901::/var/lib/tapectl:/usr/sbin/nologin" >>"$S/passwd""#,
        );
        h.stub(
            "usermod",
            r#"[ "$1 $2 $3 $4" = "-a -G tape tapectl" ] || exit 9
sed 's/^\(tape:.*\)$/\1,tapectl/' "$S/group" >"$S/group.n" && mv "$S/group.n" "$S/group""#,
        );
        h.stub("chown", "");
        h.stub("systemd-tmpfiles", "");
        h.stub(
            "systemctl",
            r#"verb=$1; for u; do :; done
case $verb in
is-active) if [ -f "$S/active/$u" ]; then cat "$S/active/$u"; else echo inactive; exit 3; fi ;;
is-enabled) [ -e "$S/enabled/$u" ] ;;
stop) rm "$S/active/$u" ;;
start) echo active >"$S/active/$u" ;;
disable) rm "$S/enabled/$u" ;;
daemon-reload) ;;
*) exit 9 ;;
esac"#,
        );
        h.stub(
            "pgrep",
            r#"[ "$1 $2" = "-x -u" ] && [ "$4" = tapectl ] || exit 2
[ -s "$S/pids" ] || exit 1
cat "$S/pids""#,
        );
        h.stub(
            "dpkg",
            r#"case $1 in
--compare-versions)
  [ "$3" = lt ] || exit 2
  [ "$2" != "$4" ] && [ "$(printf '%s\n%s\n' "$2" "$4" | sort -V | head -n 1)" = "$2" ] ;;
--verify) if [ -f "$S/verify" ]; then cat "$S/verify"; exit 1; fi ;;
*) exit 9 ;;
esac"#,
        );
        h.stub(
            "runuser",
            r#"[ "$1 $2 $3" = "-u tapectl --" ] || exit 9
shift 3; VIA_RUNUSER=yes exec "$@""#,
        );
        h
    }

    /// The same host with the package's accounts and folders, an archive's
    /// config, the old program, and the three timers enabled and active.
    fn installed() -> Host {
        let h = Host::new();
        let r = h.script("postinst", &["configure", ""]);
        assert_eq!(r.code, 0, "{r:?}");
        std::fs::write(
            h.root("etc/tapectl/config.toml"),
            "[paths]\nstate = \"/var/lib/tapectl\"\nlogs = \"/var/log/tapectl\"\n",
        )
        .unwrap();
        h.old_program(
            r#"[ "$VIA_RUNUSER" = yes ] || { echo "tapectl-as-root" >>"$S/../calls"; }
[ -z "${TAPECTL_HOME+set}" ] || { echo "tapectl-with-TAPECTL_HOME" >>"$S/../calls"; }
echo "old-tapectl in $(pwd) HOME=$HOME: $*" >>"$S/../calls"
cat "$S/status"; [ ! -f "$S/status.err" ] || cat "$S/status.err" >&2
exit "$(cat "$S/status.rc")""#,
        );
        for t in TIMERS {
            h.enable(t);
        }
        h.clear_calls();
        h
    }

    fn enable(&self, timer: &str) {
        self.state(&format!("enabled/{timer}"), "");
        self.state(&format!("active/{timer}"), "active\n");
    }

    fn root(&self, rel: &str) -> PathBuf {
        self.dir.path().join("root").join(rel)
    }

    fn put(&self, rel: &str, text: &str) {
        let p = self.root(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn state(&self, name: &str, text: &str) {
        std::fs::write(self.dir.path().join("state").join(name), text).unwrap();
    }

    fn has_state(&self, name: &str) -> bool {
        self.dir.path().join("state").join(name).exists()
    }

    fn stub(&self, name: &str, body: &str) {
        let d = self.dir.path().display();
        stub::executable(
            &self.dir.path().join("stubs").join(name),
            &format!("#!/bin/sh\nS={d}/state\necho \"{name} $*\" >>{d}/calls\n{body}\n"),
        );
    }

    fn unstub(&self, name: &str) {
        std::fs::remove_file(self.dir.path().join("stubs").join(name)).unwrap();
    }

    fn old_program(&self, body: &str) {
        std::fs::create_dir_all(self.root("usr/bin")).unwrap();
        stub::executable(
            &self.root("usr/bin/tapectl"),
            &format!("#!/bin/sh\nS={}/state\n{body}\n", self.dir.path().display()),
        );
    }

    fn script(&self, name: &str, args: &[&str]) -> Run {
        let d = self.dir.path();
        let o = Command::new("/bin/sh")
            .arg(repo().join("packaging/debian").join(name))
            .args(args)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    d.join("stubs").display(),
                    d.join("tools").display()
                ),
            )
            .env("HOME", "/root")
            .env("TAPECTL_HOME", "/somewhere/else")
            .env("TAPECTL_PKG_ROOT", d.join("root"))
            // The real program, where a test installs it, sees no real host.
            .env("TAPECTL_HOME_POINTER", d.join("no-pointer"))
            .env("TAPECTL_SYSTEM_CONFIG", d.join("no-system-config"))
            .env("TAPECTL_SYSTEM_ROOT", d.join("root"))
            .current_dir(d)
            .output()
            .unwrap();
        Run {
            code: o.status.code().unwrap_or(-1),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    /// The order dpkg uses up to the unpack, a refusal unwound as dpkg does.
    fn upgrade(&self, old: &str, new: &str) -> Run {
        let r = self.script("prerm", &["upgrade", new]);
        assert_eq!(r.code, 0, "{r:?}");
        assert!(self.active_timers().is_empty(), "prerm stops the timers");
        let r = self.script("preinst", &["upgrade", old, new]);
        if r.code != 0 {
            self.abort(old, new);
        }
        r
    }

    fn abort(&self, old: &str, new: &str) {
        for (s, args) in [
            ("postrm", vec!["abort-upgrade", old, new]),
            ("postinst", vec!["abort-upgrade", new]),
        ] {
            let r = self.script(s, &args);
            assert_eq!(r.code, 0, "{s}: {r:?}");
        }
    }

    fn active_timers(&self) -> Vec<&'static str> {
        TIMERS
            .into_iter()
            .filter(|t| self.has_state(&format!("active/{t}")))
            .collect()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn clear_calls(&self) {
        let _ = std::fs::remove_file(self.dir.path().join("calls"));
    }

    fn pending(&self) -> Option<String> {
        std::fs::read_to_string(self.root("etc/tapectl/upgrade-pending")).ok()
    }

    /// Every path under the root with its mode, inode-free, and its bytes;
    /// and the accounts and unit states.
    fn snapshot(&self) -> BTreeMap<String, (u32, Vec<u8>)> {
        fn walk(d: &Path, top: &Path, out: &mut BTreeMap<String, (u32, Vec<u8>)>) {
            for e in std::fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                let m = std::fs::symlink_metadata(&p).unwrap();
                let bytes = match m.is_file() {
                    true => std::fs::read(&p).unwrap(),
                    false => Vec::new(),
                };
                let rel = p.strip_prefix(top).unwrap().display().to_string();
                out.insert(rel, (m.permissions().mode(), bytes));
                if m.is_dir() {
                    walk(&p, top, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        for part in ["root", "state"] {
            walk(&self.dir.path().join(part), self.dir.path(), &mut out);
        }
        out
    }
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

// ---- postinst configure ----

#[test]
fn a_first_configure_makes_the_accounts_and_folders_and_enables_nothing() {
    let h = Host::new();
    let r = h.script("postinst", &["configure", ""]);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(r.out, "next: tapectl setup --system\n");
    assert_eq!(r.err, "");
    let calls = h.calls();
    for want in [
        "groupadd --system tapectl-ops",
        "groupadd --system tapectl",
        "useradd --system --gid tapectl --home-dir /var/lib/tapectl --no-create-home \
         --shell /usr/sbin/nologin --comment tapectl service user tapectl",
        "usermod -a -G tape tapectl",
        "systemctl daemon-reload",
    ] {
        assert!(calls.iter().any(|c| c == want), "{want}: {calls:#?}");
    }
    // The rule is the package's file, found by its name.
    let tmpfiles: Vec<_> = calls
        .iter()
        .filter(|c| c.starts_with("systemd-tmpfiles"))
        .collect();
    assert_eq!(
        tmpfiles,
        [&format!(
            "systemd-tmpfiles --root={} --create tapectl.conf",
            h.dir.path().join("root").display()
        )]
    );
    assert!(repo()
        .join("packaging/tree/usr/lib/tmpfiles.d/tapectl.conf")
        .is_file());
    for (path, owner, m) in [
        ("etc/tapectl", "tapectl:tapectl-ops", 0o2750),
        ("var/lib/tapectl", "tapectl:tapectl", 0o700),
        ("var/log/tapectl", "tapectl:tapectl-ops", 0o2750),
        ("var/cache/tapectl", "tapectl:tapectl-ops", 0o2750),
    ] {
        assert_eq!(mode(&h.root(path)), m, "{path}");
        let want = format!("chown {owner} {}", h.root(path).display());
        assert!(calls.contains(&want), "{want}: {calls:#?}");
        assert_eq!(std::fs::read_dir(h.root(path)).unwrap().count(), 0);
    }
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("systemctl enable") || c.starts_with("systemctl start")),
        "{calls:#?}"
    );
    assert!(h.active_timers().is_empty());
}

#[test]
fn a_second_configure_changes_nothing() {
    let h = Host::new();
    h.script("postinst", &["configure", ""]);
    // The host's own changes to a folder stay.
    std::fs::set_permissions(
        h.root("var/log/tapectl"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let before = h.snapshot();
    h.clear_calls();
    let r = h.script("postinst", &["configure", "2.6.0"]);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(h.snapshot(), before);
    let calls = h.calls();
    for tool in ["groupadd", "useradd", "usermod", "chown"] {
        assert!(!calls.iter().any(|c| c.starts_with(tool)), "{calls:#?}");
    }
    assert!(
        calls.iter().any(|c| c.starts_with("getent passwd tapectl")),
        "the control: the second run looked"
    );
}

/// home2's own start (2026-12-29): a script of the older install had left its
/// lock file as the person who ran it, and the rehearsal could not open it.
#[test]
fn another_accounts_left_tape_lock_is_cleared_unless_it_is_held() {
    let h = Host::new();
    let lock = h.root("run/tapectl/tape.lock");
    // The service user's own stays, whoever holds it.
    h.script("postinst", &["configure", ""]);
    h.put("run/tapectl/tape.lock", "mine");
    assert_eq!(h.script("postinst", &["configure", ""]).code, 0);
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "mine");

    // Now the file is another account's than the service user's.
    h.state("passwd", "tapectl:x:4999:901::/var/lib/tapectl:/x\n");
    let held = std::fs::File::open(&lock).unwrap();
    held.lock().unwrap();
    let r = h.script("postinst", &["configure", ""]);
    assert_eq!(r.code, 0, "{r:?}");
    assert!(lock.exists());
    assert!(
        r.err.contains("sudo rm") && r.err.contains("may be in use"),
        "{r:?}"
    );
    drop(held);
    let r = h.script("postinst", &["configure", ""]);
    assert_eq!((r.code, r.err.as_str()), (0, ""), "{r:?}");
    assert!(!lock.exists());

    // A link is removed, and what it names is not touched.
    h.put("elsewhere", "kept");
    std::os::unix::fs::symlink(h.root("elsewhere"), &lock).unwrap();
    assert_eq!(h.script("postinst", &["configure", ""]).code, 0);
    assert!(lock.symlink_metadata().is_err());
    assert_eq!(
        std::fs::read_to_string(h.root("elsewhere")).unwrap(),
        "kept"
    );
}

#[test]
fn an_existing_user_with_another_home_is_left_alone() {
    let h = Host::new();
    let line = "tapectl:x:777:777::/srv/elsewhere:/bin/false\n";
    h.state("passwd", line);
    h.state("group", "tapectl:x:777:\n");
    let r = h.script("postinst", &["configure", ""]);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(h.dir.path().join("state/passwd")).unwrap(),
        line
    );
    let calls = h.calls();
    assert!(!calls.iter().any(|c| c.starts_with("useradd")));
    // No group `tape` on this host: nothing to join.
    assert!(!calls.iter().any(|c| c.starts_with("usermod")));
    // The control: the group this host did lack was made.
    assert!(calls.iter().any(|c| c == "groupadd --system tapectl-ops"));
}

#[test]
fn a_folder_that_cannot_be_given_its_owner_is_not_left_half_made() {
    let h = Host::new();
    h.stub("chown", "exit 1");
    let r = h.script("postinst", &["configure", ""]);
    assert_ne!(r.code, 0);
    assert!(r.err.contains("etc/tapectl"), "{r:?}");
    assert!(!h.root("etc/tapectl").exists());
}

#[test]
fn without_a_running_systemd_no_script_calls_systemctl() {
    let h = Host::installed();
    std::fs::remove_dir_all(h.root("run/systemd")).unwrap();
    for (s, args) in [
        ("prerm", vec!["upgrade", "2.6.1"]),
        ("preinst", vec!["upgrade", "2.6.0", "2.6.1"]),
        ("postinst", vec!["configure", "2.6.0"]),
        ("prerm", vec!["remove"]),
        ("postrm", vec!["remove"]),
        ("postrm", vec!["purge"]),
    ] {
        let r = h.script(s, &args);
        assert_eq!(r.code, 0, "{s} {args:?}: {r:?}");
    }
    let calls = h.calls();
    assert!(!calls.iter().any(|c| c.starts_with("systemctl")));
    assert!(calls.iter().any(|c| c.starts_with("runuser")), "control");
}

// ---- preinst install ----

#[test]
fn an_install_is_refused_beside_a_script_made_install() {
    let h = Host::new();
    let r = h.script("preinst", &["install"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""), "the control");
    for f in [
        "usr/local/bin/tapectl",
        "usr/local/bin/tapectl-op",
        "usr/local/lib/tapectl/tapectl-scheduled-audit.sh",
        "etc/systemd/system/tapectl-audit.service",
        "etc/systemd/system/tapectl-backup.timer",
        "etc/tmpfiles.d/tapectl.conf",
    ] {
        let h = Host::new();
        h.put(f, "x");
        let before = h.snapshot();
        for args in [vec!["install"], vec!["install", "2.6.0", "2.6.1"]] {
            let r = h.script("preinst", &args);
            assert_eq!(r.code, 1, "{f}: {r:?}");
            let named = f.strip_suffix("/tapectl-scheduled-audit.sh").unwrap_or(f);
            assert!(r.err.contains(named), "{f}: {r:?}");
            assert!(r.err.contains("docs/install.md"), "{r:?}");
            assert_eq!(r.err.lines().count(), 1, "{r:?}");
        }
        assert_eq!(h.snapshot(), before);
    }
    // A drop-in of the host's is no script-made unit.
    let h = Host::new();
    h.put("etc/systemd/system/tapectl-audit.service.d/my.conf", "x");
    assert_eq!(h.script("preinst", &["install"]).code, 0);
}

/// The tarball's install is on the host and dpkg does not know it: to dpkg
/// this is a first install, and every check of an upgrade would be skipped.
#[test]
fn the_package_is_refused_over_the_tarballs_install() {
    let h = Host::installed();
    h.put("usr/lib/tapectl/VERSION", "2.6.0\n");
    h.put("usr/lib/tapectl/INSTALLED-FILES", "usr/bin/tapectl\n");
    let before = h.snapshot();
    for args in [vec!["install"], vec!["install", "2.6.0", "2.6.1"]] {
        let r = h.script("preinst", &args);
        assert_eq!(r.code, 1, "{r:?}");
        assert!(r.err.contains("2.6.0"), "{r:?}");
        assert!(r.err.contains("uninstall.sh"), "{r:?}");
        assert_eq!(r.err.lines().count(), 1, "{r:?}");
    }
    assert_eq!(h.snapshot(), before);
    // The tarball's own upgrade has that file too, and goes on.
    assert_eq!(h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]).code, 0);
}

// ---- preinst upgrade ----

#[test]
fn a_clean_upgrade_writes_the_mark_last_and_starts_nothing() {
    let h = Host::installed();
    let r = h.upgrade("2.6.0", "2.6.1");
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!((r.out.as_str(), r.err.as_str()), ("", ""));
    let pending = h.pending().expect("the mark");
    let words: Vec<_> = pending.split_whitespace().collect();
    assert_eq!(pending.lines().count(), 1);
    assert_eq!(words[..2], ["2.6.0", "2.6.1"]);
    assert_eq!(words[2].len(), "2027-01-01T00:00:00Z".len());
    assert_eq!(mode(&h.root("etc/tapectl/upgrade-pending")), 0o644);
    // Asked through runuser alone, with the config named, from /.
    let calls = h.calls();
    let config = h.root("etc/tapectl/config.toml");
    let asked = format!(
        "old-tapectl in / HOME=/var/lib/tapectl: --config {} setup-service sessions",
        config.display()
    );
    assert_eq!(
        calls.iter().filter(|c| c.contains("old-tapectl")).count(),
        1
    );
    assert!(calls.contains(&asked), "{calls:#?}");
    assert!(
        !calls.iter().any(|c| c.starts_with("tapectl-")),
        "{calls:#?}"
    );

    let r = h.script("postinst", &["configure", "2.6.0"]);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(r.out, "upgrade not finished: run tapectl setup --system\n");
    assert!(h.active_timers().is_empty());
    assert!(h.pending().is_some(), "setup removes it");
}

/// Each refusal, with its own words, before anything but the timers changed;
/// and the timers run again when dpkg has unwound.
#[test]
fn each_refusal_of_an_upgrade_leaves_the_host_as_it_was() {
    type Prepare = fn(&Host);
    let cases: [(&str, Prepare, &[&str]); 10] = [
        (
            "a process",
            |h| h.state("pids", "4711\n4712\n"),
            &["is running (pid 4711 4712)"],
        ),
        (
            "a service",
            |h| h.state("active/tapectl-backup.service", "activating\n"),
            &["tapectl-backup.service is running now (activating)"],
        ),
        (
            "an interrupted session",
            |h| {
                h.state(
                    "status",
                    "{\n  \"home\": \"/x\",\n  \"interrupted\": [\n    \"L6-0001\",\n    \"L6-0002\"\n  ]\n}\n",
                )
            },
            &["interrupted on L6-0001,L6-0002", "volume resume"],
        ),
        (
            "a busy catalog",
            |h| {
                h.state(
                    "status",
                    r#"{"error": "the \"catalog\" is locked", "exit_code": 75, "interrupted": null}"#,
                );
                h.state("status.rc", "75");
            },
            &["is busy", r#"the \"catalog\" is locked"#],
        ),
        (
            "a catalog it cannot read",
            |h| {
                h.state(
                    "status",
                    r#"{"error": "tapectl is not initialized at /x", "exit_code": 2, "interrupted": null}"#,
                );
                h.state("status.rc", "2");
            },
            &["could not say", "exit 2", "not initialized at /x"],
        ),
        (
            "no JSON",
            |h| {
                h.state("status", "");
                h.state("status.err", "error: unexpected argument\n");
                h.state("status.rc", "2");
            },
            &["could not say", "error: unexpected argument"],
        ),
        (
            "no list",
            |h| {
                h.state(
                    "status",
                    r#"{"interrupted": null, "note": "needs the service user"}"#,
                )
            },
            &["could not say", "exit 0"],
        ),
        (
            "a list with a failing exit",
            |h| h.state("status.rc", "70"),
            &["could not say", "exit 70"],
        ),
        (
            "the key inside a string",
            |h| {
                h.state(
                    "status",
                    r#"{"note": "x,\"interrupted\":[]", "interrupted": null}"#,
                )
            },
            &["could not say"],
        ),
        (
            "the service user cannot be entered",
            |h| h.stub("runuser", "echo 'runuser: no' >&2; exit 1"),
            &["could not say", "runuser: no"],
        ),
    ];
    for (what, prepare, words) in cases {
        let h = Host::installed();
        prepare(&h);
        let before = h.snapshot();
        let r = h.upgrade("2.6.0", "2.6.1");
        assert_eq!(r.code, 1, "{what}: {r:?}");
        for w in words {
            assert!(r.err.contains(w), "{what}: {w:?} in {r:?}");
        }
        assert_eq!(r.err.lines().count(), 1, "{what}: one line: {r:?}");
        assert_eq!(h.active_timers(), TIMERS, "{what}: they run again");
        assert_eq!(h.snapshot(), before, "{what}: nothing changed");
    }
}

#[test]
fn each_state_of_a_service_that_is_not_idle_refuses() {
    for s in SERVICES {
        for (state, want) in [
            ("active", 1),
            ("reloading", 1),
            ("deactivating", 1),
            ("failed", 0),
        ] {
            let h = Host::installed();
            h.state(&format!("active/{s}"), state);
            let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
            assert_eq!(r.code, want, "{s} {state}: {r:?}");
            assert_eq!(h.pending().is_some(), want == 0);
        }
    }
}

#[test]
fn a_downgrade_wants_roots_own_word_and_configure_takes_it_back() {
    for dpkg in [true, false] {
        let h = Host::installed();
        if !dpkg {
            h.unstub("dpkg");
        }
        // 2.10.0 is newer than 2.9.1: compared as versions, not as text.
        let before = h.snapshot();
        let r = h.upgrade("2.10.0", "2.9.1");
        assert_eq!(r.code, 1, "dpkg {dpkg}: {r:?}");
        assert!(r.err.contains("2.9.1 is older than the installed 2.10.0"));
        assert!(r.err.contains("allow-downgrade"), "{r:?}");
        assert_eq!(h.snapshot(), before);
        // Refused before the old program was asked anything.
        assert!(!h.calls().iter().any(|c| c.starts_with("runuser")));
        assert_eq!(h.upgrade("2.9.1", "2.10.0").code, 0, "the control");
        h.script("postrm", &["abort-upgrade", "2.9.1", "2.10.0"]);

        h.put("etc/tapectl/allow-downgrade", "");
        let r = h.upgrade("2.10.0", "2.9.1");
        assert_eq!(r.code, 0, "dpkg {dpkg}: {r:?}");
        assert!(h.pending().unwrap().starts_with("2.10.0 2.9.1 "));
        assert!(h.root("etc/tapectl/allow-downgrade").exists());
        h.script("postinst", &["configure", "2.10.0"]);
        assert!(!h.root("etc/tapectl/allow-downgrade").exists());
    }
    // The folder is the service user's; its own file is not root's word.
    let h = Host::installed();
    h.put("etc/tapectl/allow-downgrade", "");
    let id = h.dir.path().join("stubs/id");
    stub::executable(&id, "#!/bin/sh\necho 4242\n");
    let r = h.script("preinst", &["upgrade", "2.6.1", "2.6.0"]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("root did not make it"), "{r:?}");
}

/// An installed program that cannot answer is what a rollback, or a fixed
/// release, is installed for: root's own word gets past "could not say". It
/// never gets past a session that is known to be open, nor a busy catalog.
#[test]
fn roots_word_gets_past_a_program_that_cannot_answer_and_nothing_else() {
    // (from, to, the word that counts there, the one that does not)
    let ways = [
        ("2.6.1", "2.6.0", "allow-downgrade", None),
        (
            "2.6.1",
            "2.6.2",
            "allow-unread-session",
            Some("allow-downgrade"),
        ),
    ];
    let unreadable =
        r#"{"error": "failed to load config: x", "exit_code": 2, "interrupted": null}"#;
    for (old, new, word, other) in ways {
        let word = format!("etc/tapectl/{word}");
        let h = Host::installed();
        h.state("status", unreadable);
        h.state("status.rc", "2");
        if let Some(other) = other {
            h.put(&format!("etc/tapectl/{other}"), "");
            let before = h.snapshot();
            let r = h.upgrade(old, new);
            assert_eq!(r.code, 1, "{old} to {new}: {r:?}");
            assert!(r.err.contains(&word), "the refusal names it: {r:?}");
            assert!(r.err.contains("failed to load config: x"), "{r:?}");
            assert_eq!(r.err.lines().count(), 1, "{r:?}");
            assert_eq!(h.snapshot(), before);
        }
        h.put(&word, "");

        // A list that names a tape refuses, whatever else the program said.
        for rc in ["0", "2"] {
            h.state("status", r#"{"interrupted": ["L6-0001"]}"#);
            h.state("status.rc", rc);
            let r = h.upgrade(old, new);
            assert_eq!(r.code, 1, "{old} to {new}, exit {rc}: {r:?}");
            assert!(r.err.contains("interrupted on L6-0001."), "{r:?}");
        }
        // Busy is another tapectl's work: it ends by itself.
        h.state("status", r#"{"error": "locked", "interrupted": null}"#);
        h.state("status.rc", "75");
        let r = h.upgrade(old, new);
        assert_eq!(r.code, 1, "{old} to {new}: {r:?}");
        assert!(r.err.contains("is busy"), "{r:?}");
        assert_eq!(h.pending(), None);

        h.state("status", unreadable);
        h.state("status.rc", "2");
        let r = h.upgrade(old, new);
        assert_eq!(r.code, 0, "{old} to {new}: {r:?}");
        // Said, since nobody looked.
        assert!(r.err.contains("failed to load config: x"), "{r:?}");
        assert!(r.err.contains(&word), "{r:?}");
        assert!(h.pending().unwrap().starts_with(&format!("{old} {new} ")));
        // It is one time's word.
        assert!(h.root(&word).exists());
        h.script("postinst", &["configure", old]);
        assert!(!h.root(&word).exists());
    }
    // The folder is the service user's; its own file is not root's word.
    let h = Host::installed();
    h.state("status.rc", "2");
    h.put("etc/tapectl/allow-unread-session", "");
    stub::executable(&h.dir.path().join("stubs/id"), "#!/bin/sh\necho 4242\n");
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("root did not make it"), "{r:?}");
}

/// pgrep is not in every minimal system: without it /proc is read.
#[test]
fn without_pgrep_the_processes_are_read_from_proc() {
    let uid = std::fs::metadata(repo()).unwrap().uid();
    let process = |h: &Host, pid: &str, name: &str, effective: u32| {
        h.put(&format!("proc/{pid}/comm"), &format!("{name}\n"));
        h.put(
            &format!("proc/{pid}/status"),
            &format!("Name:\t{name}\nUid:\t0\t{effective}\t0\t0\n"),
        );
    };
    for broken in [false, true] {
        let h = Host::installed();
        // The stub accounts give the service user the uid of this process.
        assert_eq!(
            uid.to_string(),
            std::fs::read_to_string(h.dir.path().join("state/passwd"))
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .split(':')
                .nth(2)
                .unwrap()
        );
        if broken {
            h.stub("pgrep", "exit 3");
        } else {
            h.unstub("pgrep");
        }
        process(&h, "10", "bash", uid);
        process(&h, "11", "tapectl", uid + 1);
        // One that ended while it was looked at.
        std::fs::create_dir_all(h.root("proc/12")).unwrap();
        h.put("proc/13/comm", "tapectl\n");
        let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
        assert_eq!((r.code, r.err.as_str()), (0, ""), "another's");
        process(&h, "14", "tapectl", uid);
        let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.2"]);
        assert_eq!(r.code, 1);
        assert!(r.err.contains("(pid 14)"), "{r:?}");
    }
}

#[test]
fn a_host_with_no_program_or_no_archive_has_nothing_to_ask() {
    for gone in ["usr/bin/tapectl", "etc/tapectl/config.toml"] {
        let h = Host::installed();
        std::fs::remove_file(h.root(gone)).unwrap();
        let r = h.upgrade("2.6.0", "2.6.1");
        assert_eq!(r.code, 0, "{gone}: {r:?}");
        assert!(!h.calls().iter().any(|c| c.starts_with("runuser")));
        assert!(h.pending().is_some());
    }
}

/// G31: the same version again replaces files and is no upgrade.
#[test]
fn the_same_version_again_leaves_no_mark_and_the_timers_running() {
    let h = Host::installed();
    // One the host had switched off stays off.
    for f in ["enabled", "active"] {
        std::fs::remove_file(h.dir.path().join(format!("state/{f}/tapectl-audit.timer"))).unwrap();
    }
    // A damaged program is what a reinstall repairs, so it is not asked.
    h.state("status.rc", "139");
    let before = h.snapshot();
    assert_eq!(h.upgrade("2.6.0", "2.6.0").code, 0);
    assert_eq!(h.pending(), None);
    let r = h.script("postinst", &["configure", "2.6.0"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (0, "next: tapectl setup --system\n"),
        "{r:?}"
    );
    assert_eq!(h.active_timers(), TIMERS[1..]);
    assert_eq!(h.snapshot(), before);
    // A running job still refuses it.
    h.state("pids", "9\n");
    assert_eq!(h.upgrade("2.6.0", "2.6.0").code, 1);
}

/// The unpack failed after `preinst` had written the mark.
#[test]
fn an_aborted_upgrade_takes_the_mark_away_and_starts_the_timers_again() {
    let h = Host::installed();
    let before = h.snapshot();
    assert_eq!(h.upgrade("2.6.0", "2.6.1").code, 0);
    assert!(h.pending().is_some() && h.active_timers().is_empty());
    h.abort("2.6.0", "2.6.1");
    assert_eq!(h.active_timers(), TIMERS);
    assert_eq!(h.snapshot(), before);
}

/// 2.6.0 to 2.6.1 was never finished when 2.6.2 comes: the mark names both
/// ends, and an abort gives the unfinished one its mark back, with the timers
/// still held.
#[test]
fn an_unfinished_upgrade_is_carried_on_and_comes_back_after_an_abort() {
    let h = Host::installed();
    assert_eq!(h.upgrade("2.6.0", "2.6.1").code, 0);
    let first = h.pending();
    let before = h.snapshot();

    assert_eq!(h.script("prerm", &["upgrade", "2.6.2"]).code, 0);
    let r = h.script("preinst", &["upgrade", "2.6.1", "2.6.2"]);
    assert_eq!(r.code, 0, "{r:?}");
    assert!(h.pending().unwrap().starts_with("2.6.0 2.6.2 "));
    h.abort("2.6.1", "2.6.2");
    assert_eq!(h.pending(), first);
    assert!(h.active_timers().is_empty(), "still held");
    assert_eq!(h.snapshot(), before);

    // Refused before the mark was touched: the same.
    h.state("pids", "5\n");
    assert_eq!(h.script("preinst", &["upgrade", "2.6.1", "2.6.2"]).code, 1);
    h.abort("2.6.1", "2.6.2");
    assert_eq!(h.pending(), first);
    h.state("pids", "");

    // The way back to 2.6.0 is a downgrade from 2.6.1, and says so.
    h.put("etc/tapectl/allow-downgrade", "");
    assert_eq!(h.script("preinst", &["upgrade", "2.6.1", "2.6.0"]).code, 0);
    assert!(h.pending().unwrap().starts_with("2.6.1 2.6.0 "));
    h.script("postinst", &["configure", "2.6.1"]);
    assert!(!h.root("etc/tapectl/upgrade-pending.previous").exists());
}

/// The time carried on with the first version is the first upgrade's: the
/// finish knows the catalog copies of the whole chain by it.
#[test]
fn an_unfinished_upgrade_keeps_the_time_it_began() {
    let since = "2026-01-02T03:04:05Z";
    let mark = |begun: &str, new: &str| {
        let h = Host::installed();
        h.put("etc/tapectl/upgrade-pending", begun);
        h.put("etc/tapectl/allow-downgrade", "");
        assert_eq!(h.script("preinst", &["upgrade", "2.6.1", new]).code, 0);
        h.pending().unwrap()
    };
    let begun = format!("2.6.0 2.6.1 {since}\n");
    assert_eq!(mark(&begun, "2.6.2"), format!("2.6.0 2.6.2 {since}\n"));
    // A way back is an upgrade of its own, and so is one after a mark that
    // names another version. A time that is none is not carried on.
    for (begun, new, versions) in [
        (begun.as_str(), "2.6.0", "2.6.1 2.6.0 "),
        (
            "2.5.0 2.6.0 2026-01-02T03:04:05Z\n",
            "2.6.2",
            "2.6.1 2.6.2 ",
        ),
        ("2.6.0 2.6.1\n", "2.6.2", "2.6.0 2.6.2 "),
        ("2.6.0 2.6.1 a b\n", "2.6.2", "2.6.0 2.6.2 "),
    ] {
        let mark = mark(begun, new);
        let time = mark.strip_prefix(versions).expect(&mark).trim_end();
        assert_eq!(time.len(), since.len(), "{mark}");
        assert_ne!(time, since, "{mark}");
    }
}

/// The unfinished version put back again: refused or aborted, the mark that
/// holds the timers stays.
#[test]
fn an_aborted_reinstall_keeps_an_unfinished_upgrades_mark() {
    let h = Host::installed();
    assert_eq!(h.upgrade("2.6.0", "2.6.1").code, 0);
    let mark = h.pending();
    h.state("pids", "5\n");
    assert_eq!(h.upgrade("2.6.1", "2.6.1").code, 1);
    assert_eq!(h.pending(), mark);
    h.state("pids", "");
    assert_eq!(h.upgrade("2.6.1", "2.6.1").code, 0);
    h.abort("2.6.1", "2.6.1");
    assert_eq!(h.pending(), mark);
    assert!(h.active_timers().is_empty());
}

/// `prerm remove` disabled the timers, so an install after it says what turns
/// them on again.
#[test]
fn an_install_after_a_remove_names_the_setup() {
    let h = Host::installed();
    assert_eq!(h.script("prerm", &["remove"]).code, 0);
    assert_eq!(h.script("preinst", &["install", "2.6.0", "2.6.1"]).code, 0);
    let r = h.script("postinst", &["configure", "2.6.0"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (0, "next: tapectl setup --system\n")
    );
    assert!(h.active_timers().is_empty());
}

/// An upgrade was not finished, and the package removed. Another version
/// installed then is no upgrade, and its setup refuses a mark that names a
/// program that is not here: the mark says what an upgrade from the version it
/// names would. An older version is a way back, never "nothing to finish":
/// the version left may have changed the catalog's schema.
#[test]
fn a_mark_left_by_a_remove_names_what_is_installed_next() {
    let since = "2026-01-02T03:04:05Z";
    for (left, installed, versions, same_time) in [
        ("2.6.0 2.6.1", "2.6.2", "2.6.0 2.6.2 ", true),
        ("2.6.0 2.6.1", "2.6.1", "2.6.0 2.6.1 ", true),
        ("2.6.0 2.6.1", "2.6.0", "2.6.1 2.6.0 ", false),
        ("2.6.0 2.6.3", "2.6.2", "2.6.3 2.6.2 ", false),
        ("2.6.1 2.6.0", "2.6.1", "2.6.0 2.6.1 ", false),
        ("2.6.0 2.6.1", "nothing", "2.6.0 2.6.1 ", true),
    ] {
        let h = Host::installed();
        h.put("etc/tapectl/upgrade-pending", &format!("{left} {since}\n"));
        assert_eq!(h.script("prerm", &["remove"]).code, 0);
        assert_eq!(h.script("postrm", &["remove"]).code, 0);
        h.old_program(&format!("echo 'tapectl {installed} (abc1234)'"));
        let args = ["install", "2.6.1", installed];
        assert_eq!(h.script("preinst", &args).code, 0);
        let r = h.script("postinst", &["configure", "2.6.1"]);
        assert_eq!(r.code, 0, "{r:?}");
        assert!(r.out.contains("not finished"), "{r:?}");
        let mark = h.pending().unwrap();
        let time = mark.strip_prefix(versions).expect(&mark).trim_end();
        assert_eq!(time.len(), since.len(), "{mark}");
        assert_eq!(time == since, same_time, "{mark}");
    }
}

/// The config folder is the service user's: root's write follows no link.
#[test]
fn the_mark_is_never_written_through_a_link() {
    let h = Host::installed();
    h.put("etc/victim", "keep\n");
    std::os::unix::fs::symlink(h.root("etc/victim"), h.root("etc/tapectl/upgrade-pending"))
        .unwrap();
    assert_eq!(h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]).code, 0);
    assert_eq!(
        std::fs::read_to_string(h.root("etc/victim")).unwrap(),
        "keep\n"
    );
    assert!(h.pending().unwrap().starts_with("2.6.0 2.6.1 "));
}

/// G24: a unit changed by hand is named and refuses nothing.
#[test]
fn units_changed_by_hand_are_named() {
    let h = Host::installed();
    h.state(
        "verify",
        "??5??????   /usr/lib/systemd/system/tapectl-audit.timer\n\
         ??5?????? c /usr/share/doc/tapectl/install.md\n",
    );
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r
        .out
        .contains("  /usr/lib/systemd/system/tapectl-audit.timer\n"));
    assert!(r.out.contains("systemctl edit"));
    assert!(!r.out.contains("install.md"), "{r:?}");
}

/// The words the script looks for are the real program's: a change of
/// `setup-service sessions` fails here. The question changes nothing, on a
/// catalog whose schema this program would migrate at any other command.
#[test]
fn the_real_programs_answers_are_understood() {
    let h = Host::installed();
    let exe = env!("CARGO_BIN_EXE_tapectl");
    std::fs::remove_file(h.root("usr/bin/tapectl")).unwrap();
    std::os::unix::fs::symlink(exe, h.root("usr/bin/tapectl")).unwrap();
    let config = h.root("etc/tapectl/config.toml");
    std::fs::remove_file(&config).unwrap();
    // One folder, the config beside the catalog.
    let init = Command::new(exe)
        .arg("--home")
        .arg(h.root("etc/tapectl"))
        .args(["init", "--operator", "op", "--no-escrow"])
        .env("HOME", h.dir.path())
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    assert!(config.is_file());
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""), "{r:?}");

    let db = h.root("etc/tapectl/tapectl.db");
    let remove_the_catalog = || {
        for f in ["tapectl.db", "tapectl.db-wal", "tapectl.db-shm"] {
            let _ = std::fs::remove_file(h.root("etc/tapectl").join(f));
        }
    };
    remove_the_catalog();
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(include_str!("../src/db/migrations/001_baseline.sql"))
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
    }
    let before = std::fs::read(&db).unwrap();
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""), "{r:?}");
    assert!(std::fs::read(&db).unwrap() == before, "a pass changed it");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
             VALUES (1, 'L6-0009', 'lto', 'x', 1, 'initialized');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (1, 1, 1, 'interrupted');",
        )
        .unwrap();
    }
    let before = std::fs::read(&db).unwrap();
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("interrupted on L6-0009."), "{r:?}");
    assert!(
        std::fs::read(&db).unwrap() == before,
        "a refusal changed it"
    );

    // The keys are there and the catalog is not: a lost one, not a new host.
    remove_the_catalog();
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("keys and no catalog"), "{r:?}");
}

/// A setup that stopped between the config and the archive has no session, so
/// it is upgraded. Without its state folder, which may be on a disk that is not
/// mounted, it is refused; the refusal names the setup, and the way round when
/// the setup cannot be finished.
#[test]
fn a_setup_that_stopped_before_the_archive_is_told_both_ways_on() {
    let h = Host::installed();
    std::fs::remove_file(h.root("usr/bin/tapectl")).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_tapectl"), h.root("usr/bin/tapectl")).unwrap();
    let word = "etc/tapectl/allow-unread-session";
    let state = h.root("srv/state");
    h.put(
        "etc/tapectl/config.toml",
        &format!("[paths]\nstate = {state:?}\n"),
    );
    std::fs::create_dir_all(&state).unwrap();
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""), "{r:?}");
    std::fs::remove_file(h.root("etc/tapectl/upgrade-pending")).unwrap();

    std::fs::remove_dir(&state).unwrap();
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("srv/state"), "{r:?}");
    let (_, after) = r.err.split_once("tapectl setup --system").expect("setup");
    assert!(after.contains("no archive"), "{r:?}");
    assert!(after.contains(word), "{r:?}");
    assert_eq!(r.err.lines().count(), 1, "{r:?}");
    assert_eq!(h.pending(), None);

    h.put(word, "");
    let r = h.script("preinst", &["upgrade", "2.6.0", "2.6.1"]);
    assert_eq!(r.code, 0, "{r:?}");
    assert!(h.pending().is_some());
}

// ---- remove and purge ----

/// What holds the archive, wherever the host put it.
fn fill(h: &Host) -> Vec<&'static str> {
    let kept = vec![
        "etc/tapectl/config.toml",
        "var/lib/tapectl/keys/op.key",
        "var/lib/tapectl/tapectl.db",
        "var/lib/tapectl/staging/1.age",
        "var/log/tapectl/setup.log",
        "var/backups/tapectl/tapectl-1.db",
        "srv/copies/tapectl-1.db",
        "etc/systemd/system/tapectl-backup.service.d/ping.conf",
    ];
    for f in &kept {
        if *f != "etc/tapectl/config.toml" {
            h.put(f, f);
        }
    }
    for s in ["audit", "backup", "drive-poll"] {
        h.put(
            &format!("etc/systemd/system/tapectl-{s}.service.d/10-paths.conf"),
            "x",
        );
    }
    h.put(
        "etc/default/tapectl",
        "TAPECTL_BACKUP_KEEP=14\nTAPECTL_BACKUP_DIR=/srv/copies\n",
    );
    h.put("etc/default/other", "x");
    h.put("etc/sudoers.d/tapectl-ops", "x");
    h.put("etc/sudoers.d/other", "x");
    h.put("var/cache/tapectl/heir-kit/COVER.txt", "x");
    h.put("run/tapectl/tape.lock", "");
    kept
}

#[test]
fn remove_and_purge_leave_the_archive_and_name_it() {
    let h = Host::installed();
    let kept = fill(&h);
    let read = |h: &Host| -> Vec<Vec<u8>> {
        kept.iter()
            .map(|f| std::fs::read(h.root(f)).unwrap_or_else(|e| panic!("{f}: {e}")))
            .collect()
    };
    let bytes = read(&h);

    assert_eq!(h.script("prerm", &["remove"]).code, 0);
    assert!(h.active_timers().is_empty());
    assert!(TIMERS.iter().all(|t| !h.has_state(&format!("enabled/{t}"))));
    let before = h.snapshot();
    h.clear_calls();
    assert_eq!(h.script("postrm", &["remove"]).code, 0);
    assert_eq!(h.calls(), ["systemctl daemon-reload"]);
    assert_eq!(h.snapshot(), before);
    assert!(
        h.root("etc/default/tapectl").exists(),
        "purge's, not remove's"
    );

    let r = h.script("postrm", &["purge"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""), "{r:?}");
    assert_eq!(read(&h), bytes);
    for gone in [
        "etc/default/tapectl",
        "etc/sudoers.d/tapectl-ops",
        "etc/systemd/system/tapectl-audit.service.d",
        "etc/systemd/system/tapectl-backup.service.d/10-paths.conf",
        "etc/systemd/system/tapectl-drive-poll.service.d",
        "var/cache/tapectl",
        "run/tapectl",
    ] {
        assert!(!h.root(gone).exists(), "{gone}");
    }
    for others in ["etc/default/other", "etc/sudoers.d/other", "var/cache"] {
        assert!(h.root(others).exists(), "{others}");
    }
    assert!(!h
        .calls()
        .iter()
        .any(|c| c.starts_with("user") || c.starts_with("group")));
    for line in [
        "sudo rm -rf /srv/copies\n",
        "sudo rm -rf /var/lib/tapectl\n",
        "sudo rm -rf /var/lib/tapectl/staging\n",
        "sudo rm -rf /var/log/tapectl\n",
        "sudo userdel tapectl\n",
        "sudo groupdel tapectl-ops\n",
        "THE ONLY PRIVATE KEYS",
    ] {
        assert!(r.out.contains(line), "{line:?}: {}", r.out);
    }
    // Purge again, and on a host that never had a thing.
    assert_eq!(h.script("postrm", &["purge"]).code, 0);
    assert_eq!(Host::new().script("postrm", &["purge"]).code, 0);
}

/// The lines name this host's folders; a value that cannot stand in a command
/// as it is names the default.
#[test]
fn purge_names_the_folders_of_the_host() {
    let h = Host::installed();
    h.put(
        "etc/tapectl/config.toml",
        "[tar]\nstate = \"/not/this\"\n\n[paths]\n# state = \"/nor/this\"\nstate = \"/srv/meta/tapectl\"\n\n\
         [staging]\ndirectory = '/srv/acache/tapectl/staging' # the big disk\n",
    );
    h.put(
        "etc/default/tapectl",
        "TAPECTL_BACKUP_DIR=\"/srv/x; rm -rf /\"\n",
    );
    let r = h.script("postrm", &["purge"]);
    for line in [
        "sudo rm -rf /srv/meta/tapectl /var/lib/tapectl\n",
        "sudo rm -rf /srv/meta/tapectl/logs\n",
        "sudo rm -rf /srv/acache/tapectl/staging\n",
        "sudo rm -rf /var/backups/tapectl\n",
    ] {
        assert!(r.out.contains(line), "{line:?}: {}", r.out);
    }
    assert!(!r.out.contains("/this") && !r.out.contains("/srv/x"));
}

#[test]
fn a_remove_is_refused_while_a_service_runs_and_changes_nothing() {
    for s in SERVICES {
        let h = Host::installed();
        h.state(&format!("active/{s}"), "activating\n");
        let before = h.snapshot();
        let r = h.script("prerm", &["remove"]);
        assert_eq!(r.code, 1, "{s}: {r:?}");
        assert!(r.err.contains(s), "{r:?}");
        assert_eq!(h.snapshot(), before);
        std::fs::remove_file(h.dir.path().join("state/active").join(s)).unwrap();
        assert_eq!(h.script("prerm", &["remove"]).code, 0, "the control");
    }
    // A timer that fires while they are being stopped.
    let h = Host::installed();
    let was = std::fs::read_to_string(h.dir.path().join("stubs/systemctl")).unwrap();
    stub::executable(
        &h.dir.path().join("stubs/systemctl"),
        &was.replace(
            "stop) rm",
            "stop) echo active >\"$S/active/tapectl-audit.service\"; rm",
        ),
    );
    assert_eq!(h.script("prerm", &["remove"]).code, 1);
    assert_eq!(h.script("postinst", &["abort-remove"]).code, 0);
    assert_eq!(h.active_timers(), TIMERS);
}

/// `prerm upgrade` stops timers and no job.
#[test]
fn prerm_upgrade_never_stops_a_running_job() {
    let h = Host::installed();
    h.state("active/tapectl-backup.service", "activating\n");
    assert_eq!(h.script("prerm", &["upgrade", "2.6.1"]).code, 0);
    let stopped: Vec<_> = h
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("systemctl stop"))
        .collect();
    assert_eq!(stopped, TIMERS.map(|t| format!("systemctl stop {t}")));
}

// ---- every script ----

/// Every way dpkg calls a script (R5 section 11) is known to it; one it does
/// not know is an error.
#[test]
fn every_argument_of_dpkg_is_handled() {
    let calls: [(&str, &[&str]); 25] = [
        ("preinst", &["install"]),
        ("preinst", &["install", "2.6.0", "2.6.1"]),
        ("preinst", &["upgrade", "2.6.0", "2.6.1"]),
        ("preinst", &["abort-upgrade", "2.6.1"]),
        ("postinst", &["configure", ""]),
        ("postinst", &["configure", "2.6.0"]),
        ("postinst", &["triggered", "x"]),
        ("postinst", &["abort-upgrade", "2.6.1"]),
        ("postinst", &["abort-remove"]),
        ("postinst", &["abort-remove", "in-favour", "p", "1"]),
        ("postinst", &["abort-deconfigure", "in-favour", "p", "1"]),
        ("prerm", &["remove"]),
        ("prerm", &["remove", "in-favour", "p", "1"]),
        ("prerm", &["upgrade", "2.6.1"]),
        ("prerm", &["failed-upgrade", "2.6.0", "2.6.1"]),
        ("prerm", &["deconfigure", "in-favour", "p", "1"]),
        ("postrm", &["remove"]),
        ("postrm", &["purge"]),
        ("postrm", &["upgrade", "2.6.1"]),
        ("postrm", &["failed-upgrade", "2.6.0", "2.6.1"]),
        ("postrm", &["disappear", "p", "1"]),
        ("postrm", &["abort-install"]),
        ("postrm", &["abort-install", "2.6.0", "2.6.1"]),
        ("postrm", &["abort-upgrade", "2.6.0", "2.6.1"]),
        ("postrm", &["abort-upgrade", "2.6.0"]),
    ];
    for (s, args) in calls {
        let h = Host::installed();
        let r = h.script(s, args);
        assert_eq!((r.code, r.err.as_str()), (0, ""), "{s} {args:?}: {r:?}");
        assert!(h.root("etc/tapectl/config.toml").exists());
    }
    for s in SCRIPTS {
        for args in [&["sing"][..], &[]] {
            let r = Host::installed().script(s, args);
            assert_eq!(r.code, 1, "{s} {args:?}");
            assert!(r.err.contains("does not know"), "{r:?}");
        }
    }
}

#[test]
fn lint_the_scripts_are_posix_and_never_ask() {
    for s in SCRIPTS {
        let p = repo().join("packaging/debian").join(s);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("#!/bin/sh\n"), "{s}");
        assert!(text.contains("\nset -eu\n"), "{s}");
        assert_ne!(mode(&p) & 0o111, 0, "{s} is executable");
        let code: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .map(|l| format!("{l}\n"))
            .collect();
        for never in [
            "debconf",
            "curl",
            "wget",
            "/dev/tty",
            "/dev/nst",
            "userdel -",
            " -r \"",
        ] {
            assert!(!code.contains(never), "{s}: {never}");
        }
        for shell in ["dash", "sh"] {
            if let Some(shell) = on_path(shell) {
                let o = Command::new(shell).arg("-n").arg(&p).output().unwrap();
                assert!(o.status.success(), "{s}: {o:?}");
            }
        }
        match on_path("shellcheck") {
            None => eprintln!("SKIPPED: `shellcheck` is not installed on this host"),
            Some(sc) => {
                let o = Command::new(sc).arg(&p).output().unwrap();
                assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
            }
        }
    }
}
