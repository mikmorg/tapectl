//! `tapectl setup --system` as a person runs it: the real program, whose
//! operator's half starts the service user's half through `sudo` (the plan's
//! 5 and 14).
//!
//! A temporary folder stands in for `/` (`TAPECTL_SYSTEM_ROOT`), with the
//! accounts of its own `/etc/passwd` and `/etc/group`. `PATH` is that
//! folder's `/bin` alone: `sudo` and what it runs are one script
//! ([`PROGRAMS`]), which works inside the folder, notes what was changed, and
//! refuses a program or a path it does not know. So the machine's own `sudo`,
//! accounts, units and drives are out of reach.
//!
//! **What this cannot hold**, one account being all it has: operator, service
//! user and root are the test's own uid here, so nothing is ever refused for
//! want of a right, an ownership is never wrong, `chown` and the ACLs change
//! nothing, the logs' group is not one the program finds, and sudo asks no
//! password. That, an escrow key's making (the
//! secret wants a terminal), the Heir Kit with the pinned age, systemd's own
//! judgement of the units, and a drive are a real host's to show.
//! `tests/setup_system_whole_run.rs` models the owners, rights and units.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

#[path = "common/system_host.rs"]
#[allow(dead_code)]
mod system_host;

use system_host::stub;

/// `sudo` and every program it, or setup, runs: told apart by its own name.
const PROGRAMS: &str = r#"#!/bin/sh
root='@ROOT@' notes='@NOTES@'
bin=$root/bin
name=${0##*/}
PATH=/usr/bin:/bin

refuse() { echo "$name: $*" >>"$notes/refused"; exit 97; }
changes() {
    [ "$AS_ROOT" = yes ] || refuse "not as root: $*"
    echo "$name $*" >>"$notes/changes"
}
inside() {
    case $1 in
        *..*) refuse "$1" ;;
        "$root"/*) ;;
        *) refuse "outside: $1" ;;
    esac
}
account() { grep -q "^$2:" "$root/etc/$1" || refuse "no $1 $2"; }

case $name in
sudo)
    [ "$1" != -n ] || shift
    case $1 in
    -v) exit 0 ;;
    -u)
        account passwd "$2"
        [ "$3" = -H ] && [ "$4" = "$root/usr/bin/tapectl" ] || refuse "$*"
        [ "$5" = --config ] && [ "$6" = "$root/etc/tapectl/config.toml" ] || refuse "$*"
        home=$(grep "^$2:" "$root/etc/passwd" | cut -d: -f6)
        echo "$2: $*" | sed "s|$4 $5 $6 ||" >>"$notes/tapectl"
        shift 3
        # The program closes a logs folder whose [ops] group the machine does
        # not have, and this host's group is only in this folder's /etc/group.
        logs=$root/var/log/tapectl
        chmod 2750 "$logs"
        env -i PATH="$bin" HOME="$home" TAPECTL_SYSTEM_ROOT="$root" \
            TAPECTL_SYSTEM_CONFIG="$root/etc/tapectl/config.toml" \
            TAPECTL_HOME_POINTER="$root/etc/tapectl/home" "$@"
        status=$?
        chmod 2750 "$logs"
        exit $status ;;
    -*) refuse "$*" ;;
    esac
    program=$1
    shift
    [ -x "$bin/$program" ] || refuse "no program $program"
    # This folder's programs for what it starts too (`find -exec setfacl`): the
    # machine's own setfacl wants a tapectl account the machine may not have.
    export PATH="$bin" AS_ROOT=yes
    exec "$bin/$program" "$@"
    ;;
mkdir)
    changes "$@"
    [ $# = 3 ] && [ "$1" = -m ] || refuse "$*"
    inside "$3"
    exec mkdir -m "$2" "$3" ;;
chown)
    changes "$@"
    [ $# = 2 ] || refuse "$*"
    account passwd "${1%:*}" && account group "${1#*:}"
    inside "$2"
    [ -e "$2" ] ;;
chmod)
    changes "$@"
    [ $# = 2 ] || refuse "$*"
    inside "$2"
    exec chmod "$1" "$2" ;;
install)
    changes "$@"
    case $1 in
    -d) folder=-d; shift ;;
    *) folder= ;;
    esac
    [ "$1 $3 $5" = "-m -o -g" ] || refuse "$*"
    account passwd "$4" && account group "$6"
    mode=$2
    shift 6
    for path; do inside "$path"; done
    exec install $folder -m "$mode" "$@" ;;
usermod)
    changes "$@"
    [ $# = 3 ] && [ "$1" = -aG ] || refuse "$*"
    account passwd "$3" && account group "$2"
    exec sed -i "/^$2:/{s/:\$/:$3/;t;s/\$/,$3/}" "$root/etc/group" ;;
visudo)
    [ $# = 2 ] && [ "$1" = -cf ] || refuse "$*"
    inside "$2"
    [ -s "$2" ] ;;
systemctl)
    case $1 in
    is-enabled | is-active)
        [ -e "$root/usr/lib/systemd/system/$2" ] || exit 4
        if grep -qx "$2" "$notes/enabled"; then
            [ "$1" = is-active ] && echo active || echo enabled
        else
            [ "$1" = is-active ] && echo inactive || echo disabled
            exit 1
        fi ;;
    show)
        case $2 in
        --property=NeedDaemonReload)
            shift 3
            for unit; do echo no; echo; done ;;
        -p) echo NeedDaemonReload=no ;;
        *) refuse "$*" ;;
        esac ;;
    daemon-reload) changes "$@" ;;
    enable)
        changes "$@"
        [ "$2" = --now ] || refuse "$*"
        shift 2
        printf '%s\n' "$@" >>"$notes/enabled" ;;
    *) refuse "$*" ;;
    esac ;;
findmnt) echo '/ /dev/sda2 8:2' ;;
lsblk) printf 'sda2 part\nsda disk\n' ;;
getent)
    [ $# = 3 ] || [ $# = 2 ] || refuse "$*"
    awk -F: -v id="$2" '$1 == id || $3 == id { print; found = 1 } END { exit !found * 2 }' \
        "$root/etc/$1" ;;
id)
    [ "$1" = -G ] && [ $# = 2 ] || refuse "$*"
    gid=$(grep "^$2:" "$root/etc/passwd" | cut -d: -f4)
    awk -F: -v me="$2" -v gid="$gid" \
        '$3 == gid || ("," $4 ",") ~ ("," me ",") { printf "%s ", $3 } END { print "" }' \
        "$root/etc/group" ;;
sha256sum)
    for file; do
        case $file in
        "$root/usr/lib/tapectl/age") echo "@AGE@  $file" ;;
        "$root/usr/lib/tapectl/age-keygen") echo "@KEYGEN@  $file" ;;
        *) inside "$file"; sha256sum "$file" || exit 1 ;;
        esac
    done ;;
setfacl)
    changes "$@"
    for tree; do :; done
    inside "$tree"
    echo "$tree" >>"$notes/granted" ;;
getfacl)
    # Nothing, or, once anything was granted, everything.
    [ "$1 $2 $3 $4 $5" = "-R -P -s -p --" ] && [ $# = 6 ] || refuse "$*"
    inside "$6"
    [ -s "$notes/granted" ] || exit 0
    find "$6" | while read -r path; do
        printf '# file: %s\n# owner: friend\n# group: tapectl\n' "$path"
        for of in '' default:; do
            [ -z "$of" ] || [ -d "$path" ] || continue
            for entry in user::rwx user:tapectl:rwx group::r-x mask::rwx other::r-x; do
                echo "$of$entry"
            done
        done
        echo
    done ;;
*) refuse "$*" ;;
esac
"#;

/// The names [`PROGRAMS`] answers to. The rest only look, and are the
/// machine's own ([`LOOKS`]).
const NAMES: [&str; 15] = [
    "sudo",
    "mkdir",
    "chown",
    "chmod",
    "install",
    "usermod",
    "visudo",
    "systemctl",
    "findmnt",
    "lsblk",
    "getent",
    "id",
    "sha256sum",
    "setfacl",
    "getfacl",
];
const LOOKS: [&str; 5] = ["stat", "cat", "ls", "readlink", "find"];

/// `friend`'s own group: not `tapectl-ops`, so setup adds the account to that,
/// and what needs the group goes through a new login.
const FRIENDS: u32 = 4242;

/// A host with the package installed and `friend` at its keyboard.
struct Real {
    root: PathBuf,
    tmp: TempDir,
}

impl Real {
    fn new() -> Real {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("root")).unwrap();
        std::fs::create_dir(tmp.path().join("notes")).unwrap();
        // The package's files, with their modes on the disk.
        let host = system_host::SimHost::new(&tmp.path().join("root"));
        let root = host.root.clone();
        // This host has no drive: a node of the machine's is not a test's.
        std::fs::remove_dir_all(root.join("dev")).unwrap();
        for (path, node) in host.nodes.iter().rev() {
            if path.is_symlink() || !path.exists() || *path == host.places.program() {
                continue;
            }
            let mode = std::fs::Permissions::from_mode(node.mode());
            std::fs::set_permissions(path, mode).unwrap();
        }
        let (uid, gid) = (nix::unistd::geteuid(), nix::unistd::getegid());
        let account = |name: &str, gid: u32, home: &str| {
            let home = root.join(home);
            format!("{name}:x:{uid}:{gid}::{}:/bin/bash\n", home.display())
        };
        let passwd = format!(
            "root:x:0:0::/root:/bin/bash\n{}",
            account("tapectl", gid.as_raw(), "var/lib/tapectl")
        ) + &account("friend", FRIENDS, "home/op");
        std::fs::write(root.join("etc/passwd"), passwd).unwrap();
        // The folders' group is the test's own, which is `tapectl-ops`.
        let groups = format!("root:x:0:\ntapectl-ops:x:{gid}:\ntapectl:x:{gid}:\ntape:x:26:\n")
            + &format!("friend:x:{FRIENDS}:\n");
        std::fs::write(root.join("etc/group"), groups).unwrap();
        std::fs::create_dir(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("srv/photos/2024")).unwrap();
        std::fs::write(root.join("srv/photos/2024/a.jpg"), "a").unwrap();
        let notes = tmp.path().join("notes");
        std::fs::write(notes.join("enabled"), "").unwrap();

        let age = &tapectl::crypto::heir_age::HEIR_AGE;
        let programs = PROGRAMS
            .replace("@ROOT@", root.to_str().unwrap())
            .replace("@NOTES@", notes.canonicalize().unwrap().to_str().unwrap())
            .replace("@AGE@", age.age_sha256)
            .replace("@KEYGEN@", age.keygen_sha256);
        for name in NAMES {
            let file = root.join("bin").join(name);
            let _ = std::fs::remove_file(&file);
            stub::executable(&file, &programs);
        }
        for name in LOOKS {
            let real = ["/usr/bin", "/bin"]
                .iter()
                .map(|dir| Path::new(dir).join(name))
                .find(|file| file.exists())
                .unwrap();
            std::os::unix::fs::symlink(real, root.join("bin").join(name)).unwrap();
        }
        Real { root, tmp }
    }

    /// The program, with nothing of the test's own environment.
    fn tapectl(&self, args: &[&str]) -> Output {
        Command::new(self.root.join("usr/bin/tapectl"))
            .env_clear()
            .env("PATH", self.root.join("bin"))
            .env("HOME", self.root.join("home/op"))
            .env("USER", "friend")
            .env("TMPDIR", self.root.join("tmp"))
            .env("TAPECTL_SYSTEM_ROOT", &self.root)
            .env(
                "TAPECTL_SYSTEM_CONFIG",
                self.root.join("etc/tapectl/config.toml"),
            )
            .env("TAPECTL_HOME_POINTER", self.root.join("etc/tapectl/home"))
            .env(
                "TAPECTL_TEST_SETUP_BY_ID_DIR",
                self.root.join("dev/tape/by-id"),
            )
            .env("TAPECTL_TEST_SETUP_GROUPS", "friend")
            .current_dir(self.root.join("home/op"))
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    }

    /// `setup --system ARGS`: what it printed, once it ended well and no
    /// program was asked for what it has not.
    fn setup(&self, args: &[&str]) -> String {
        let out = self.tapectl(&[&["setup", "--system"], args].concat());
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let errors = String::from_utf8_lossy(&out.stderr);
        assert_eq!(self.notes("refused"), [""; 0], "{said}{errors}");
        assert_eq!(out.status.code(), Some(0), "{said}{errors}");
        said
    }

    fn notes(&self, name: &str) -> Vec<String> {
        let text = std::fs::read_to_string(self.tmp.path().join("notes").join(name));
        text.unwrap_or_default().lines().map(String::from).collect()
    }

    /// Each file's mode and content, but the logs and SQLite's own.
    fn whole(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        walkdir::WalkDir::new(&self.root)
            .into_iter()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy();
                !["-wal", "-shm", ".log", ".db"]
                    .iter()
                    .any(|end| name.ends_with(end))
            })
            .map(|entry| {
                let mode = entry.metadata().unwrap().permissions().mode();
                let content = match entry.file_type().is_file() {
                    true => std::fs::read(entry.path()).unwrap(),
                    false => Vec::new(),
                };
                (entry.into_path(), (mode, content))
            })
            .collect()
    }
}

#[test]
fn the_program_sets_a_host_up_and_again_changes_nothing() {
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: setup refuses root");
        return;
    }
    let host = Real::new();
    let photos = host.root.join("srv/photos");
    let photos = photos.to_str().unwrap();
    let flags = [
        "--yes",
        "--no-escrow",
        "--operator-sudo",
        "--location",
        "home",
        "--tenant",
        "family",
        "--collection",
        "photos",
        "--collection-root",
        photos,
    ];

    // A dry run first: it asks the service user's half, and makes nothing.
    let before = host.whole();
    let dry: Vec<&str> = ["--dry-run"].iter().chain(&flags[1..]).copied().collect();
    let said = host.setup(&dry);
    assert!(said.contains("step 13 of 13"), "{said}");
    assert!(host.whole() == before && host.notes("changes").is_empty());

    let said = host.setup(&flags);
    assert!(said.contains("step 13 of 13"), "{said}");
    // `status` takes setup's own record for no session.
    assert!(said.contains("running: nothing"), "control: {said}");
    assert!(!said.contains("no end line"), "{said}");
    let ops = std::fs::read_to_string(host.root.join("etc/group")).unwrap();
    assert!(ops
        .lines()
        .any(|l| l.starts_with("tapectl-ops:") && l.ends_with(":friend")));
    let as_friend = |line: &String| line.starts_with("friend: ") && line.ends_with(" status");
    assert!(host.notes("tapectl").iter().any(as_friend), "{said}");
    let (whole, changes) = (host.whole(), host.notes("changes"));
    let state = host.root.join("var/lib/tapectl");
    assert!(state.join("tapectl.db").is_file());
    for unit in ["tapectl-audit.timer", "tapectl-backup.timer"] {
        assert!(
            host.notes("enabled").iter().any(|u| u == unit),
            "{unit}: {said}"
        );
    }
    let rule = std::fs::read_to_string(host.root.join("etc/sudoers.d/tapectl-ops")).unwrap();
    assert!(rule.contains("%tapectl-ops"), "{rule}");
    // It is an archive, and what was asked for is in it.
    let config = host.root.join("etc/tapectl/config.toml");
    let of = |noun: &str| {
        let out = host.tapectl(&["--config", config.to_str().unwrap(), "--json", noun, "list"]);
        assert!(out.status.success(), "{noun}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(of("location").contains("\"home\""));
    assert!(of("tenant").contains("\"family\"") && of("tenant").contains("\"friend\""));
    assert!(of("unit").contains("photos/2024"));

    assert!(changes.len() > 5, "control: {changes:?}");
    let lists = [of("location"), of("tenant"), of("unit")];
    let again = host.setup(&flags);
    assert_eq!(host.notes("changes"), changes, "{again}");
    let after = host.whole();
    let paths = |all: &BTreeMap<PathBuf, _>| all.keys().cloned().collect::<Vec<_>>();
    assert_eq!(paths(&after), paths(&whole));
    for (path, was) in &whole {
        assert!(after[path] == *was, "{} changed: {again}", path.display());
    }
    assert_eq!([of("location"), of("tenant"), of("unit")], lists);
}
