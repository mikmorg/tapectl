//! A host for `setup --system` that behaves like one: what a command does
//! changes what the next look sees.
//!
//! A suite takes it with `#[path = "common/system_host.rs"] mod system_host;`.
//!
//! The service user's half is **the real program**: each `service` line runs
//! `<root>/usr/bin/tapectl` over a temporary folder that stands in for `/`
//! (`TAPECTL_SYSTEM_ROOT`), so the two halves of setup are held to each other.
//! What a test may not do for real is a model beside the files: owners, modes,
//! ACLs, groups, mounts and systemd's units ([`Node`], [`SimHost`]). Every
//! file on the disk is the test's own account's; only the model says whose it
//! is on the host. So what depends on that (`probe-dir`, `probe-device`, who
//! may read a file) is answered from the model, in the words of the program's
//! own types.
//!
//! A command it does not know is a panic, and so is a root command on a path
//! outside the folder, a look as root that may change something, and any
//! change at all in a dry run. Each tapectl line is held to clap on its way.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::Parser;
use tapectl::cli::Cli;
use tapectl::crypto::heir_age::HEIR_AGE;
use tapectl::setup::system::host::{
    display_line, only_looks, only_reads, Account, FileKind, FileStat, GroupEntry, Host, HostError,
    Output,
};
use tapectl::setup::system::places::{SystemPlaces, Unit};
use tapectl::setup::system::service::{DeviceProbe, DirFacts, DirProbe};
use tapectl::setup::system::state::{rehearsal_record_file, RehearsalRecord};
use tapectl::setup::system::steps::tools::TOOLS;
use tapectl::setup::system::transcript::Transcript;
use tapectl::setup::system::values::Login;

#[path = "stub.rs"]
pub mod stub;

pub const SERVICE: u32 = 990;
pub const OPS: u32 = 989;
pub const TAPE: u32 = 26;
pub const OPERATOR: u32 = 1000;

const R: u8 = 4;
const W: u8 = 2;
const X: u8 = 1;

/// An ACL beside the owner's, group's and others' bits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entries {
    pub users: BTreeMap<u32, u8>,
    pub groups: BTreeMap<u32, u8>,
    pub mask: Option<u8>,
}

/// Whose a file is on the host, and who may do what with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub uid: u32,
    pub gid: u32,
    /// Setuid, setgid and sticky, as a mode's first digit.
    pub special: u32,
    pub owner: u8,
    pub group: u8,
    pub other: u8,
    pub acl: Entries,
    /// The default ACL's owner, group and other bits, and its entries.
    pub default: Option<(u8, u8, u8, Entries)>,
}

impl Node {
    pub fn new(uid: u32, gid: u32, mode: u32) -> Node {
        let digit = |shift: u32| ((mode >> shift) & 7) as u8;
        Node {
            uid,
            gid,
            special: mode >> 9 & 7,
            owner: digit(6),
            group: digit(3),
            other: digit(0),
            acl: Entries::default(),
            default: None,
        }
    }

    /// The mode as `stat` gives it: with an ACL, the mask in the group's bits.
    pub fn mode(&self) -> u32 {
        let group = self.acl.mask.unwrap_or(self.group);
        self.special << 9
            | u32::from(self.owner) << 6
            | u32::from(group) << 3
            | u32::from(self.other)
    }

    /// `chmod`: with an ACL, the group's digit goes to the mask.
    fn chmod(&mut self, mode: u32) {
        let new = Node::new(self.uid, self.gid, mode);
        (self.special, self.owner, self.other) = (new.special, new.owner, new.other);
        match &mut self.acl.mask {
            Some(mask) => *mask = new.group,
            None => self.group = new.group,
        }
    }

    /// What is made in this folder starts from.
    fn child(&self, uid: u32, gid: u32, mode: u32, is_dir: bool) -> Node {
        let mut node = Node::new(uid, gid, mode);
        if self.special & 2 != 0 {
            node.gid = self.gid;
            if is_dir {
                node.special |= 2;
            }
        }
        if let Some((_, group, _, entries)) = &self.default {
            node.acl = entries.clone();
            node.acl.mask = entries.mask.map(|m| m & node.group);
            node.group = *group;
            if is_dir {
                node.default = self.default.clone();
            }
        }
        node
    }
}

/// An account as the kernel judges it.
#[derive(Debug, Clone)]
struct Who {
    uid: u32,
    groups: BTreeSet<u32>,
}

/// What was asked of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ran {
    /// As root, or as the caller, to look.
    Look(Vec<String>),
    /// As root.
    Root(Vec<String>),
    /// `install`: what was written where.
    Install(PathBuf, String),
    /// tapectl as the service user, its arguments, and whether on the
    /// terminal.
    Service(Vec<String>),
    /// tapectl as the operator.
    Operator(Vec<String>),
}

/// The host. A clone is a second process on the same one.
pub struct SimHost {
    pub root: PathBuf,
    pub places: SystemPlaces,
    pub nodes: BTreeMap<PathBuf, Node>,
    pub users: BTreeMap<String, Account>,
    pub groups: BTreeMap<String, GroupEntry>,
    /// Where, from what, its number.
    pub mounts: Vec<(PathBuf, String, String)>,
    /// The disks under a source.
    pub disks: BTreeMap<String, Vec<String>>,
    pub enabled: BTreeSet<String>,
    pub active: BTreeSet<String>,
    pub reload_owed: bool,
    /// The groups the caller's process has: a login's, not the account's now.
    pub login_groups: BTreeSet<u32>,
    pub yes: bool,
    pub dry_run: bool,
    pub transcript: Transcript,
    pub ran: Vec<Ran>,
    /// How many more changes happen before the machine is gone.
    pub changes_left: Option<usize>,
}

fn strings(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|w| w.to_string()).collect()
}

fn rwx(bits: u8) -> String {
    [(R, 'r'), (W, 'w'), (X, 'x')]
        .iter()
        .map(|(bit, c)| if bits & bit != 0 { *c } else { '-' })
        .collect()
}

fn gone(argv: &[String]) -> HostError {
    HostError::Spawn {
        line: display_line(argv),
        source: std::io::Error::other("the machine stopped"),
    }
}

impl SimHost {
    /// A host with the package installed, `op` its operator, one tape drive
    /// and one disk. `root` stands in for `/`.
    pub fn new(root: &Path) -> SimHost {
        let root = root.canonicalize().unwrap();
        let places = SystemPlaces::under(&root);
        let account = |name: &str, uid, home: PathBuf| Account {
            name: name.into(),
            uid,
            gid: uid,
            home,
            shell: "/bin/bash".into(),
        };
        let group = |name: &str, gid| GroupEntry {
            name: name.into(),
            gid,
            members: Vec::new(),
        };
        let mut host = SimHost {
            users: [
                account("root", 0, root.join("root")),
                account("tapectl", SERVICE, places.default_state_dir()),
                account("op", OPERATOR, root.join("home/op")),
            ]
            .into_iter()
            .map(|a| (a.name.clone(), a))
            .collect(),
            groups: [
                group("root", 0),
                group("tape", TAPE),
                group("tapectl", SERVICE),
                group("tapectl-ops", OPS),
                group("op", OPERATOR),
            ]
            .into_iter()
            .map(|g| (g.name.clone(), g))
            .collect(),
            mounts: vec![("/".into(), "/dev/sda2".into(), "8:2".into())],
            disks: [("/dev/sda2".to_string(), vec!["sda".to_string()])].into(),
            nodes: BTreeMap::new(),
            enabled: BTreeSet::new(),
            active: BTreeSet::new(),
            reload_owed: false,
            login_groups: [OPERATOR].into(),
            yes: false,
            dry_run: false,
            transcript: Transcript::new(),
            ran: Vec::new(),
            changes_left: None,
            root,
            places,
        };
        host.install_the_package();
        host
    }

    /// Put a file or a folder on the host.
    pub fn put(&mut self, path: impl AsRef<Path>, node: Node, content: Option<&str>) {
        let path = path.as_ref();
        self.folders_above(path);
        match content {
            Some(text) => std::fs::write(path, text).unwrap(),
            None => std::fs::create_dir_all(path).unwrap(),
        }
        self.nodes.insert(path.to_path_buf(), node);
    }

    pub fn folders_above(&mut self, path: &Path) {
        let mut above: Vec<PathBuf> = path
            .ancestors()
            .skip(1)
            .filter(|p| p.starts_with(&self.root))
            .map(Path::to_path_buf)
            .collect();
        above.reverse();
        for dir in above {
            std::fs::create_dir_all(&dir).unwrap();
            self.nodes
                .entry(dir)
                .or_insert_with(|| Node::new(0, 0, 0o755));
        }
    }

    fn install_the_package(&mut self) {
        let p = self.places.clone();
        self.put(p.config_dir(), Node::new(SERVICE, OPS, 0o2750), None);
        let private = Node::new(SERVICE, SERVICE, 0o700);
        self.put(p.default_state_dir(), private.clone(), None);
        let shared = Node::new(SERVICE, OPS, 0o2750);
        self.put(p.default_logs_dir(), shared.clone(), None);
        self.put(p.cache_dir(), shared, None);
        self.put(p.run_dir(), private, None);
        self.put(
            self.root.join("home/op"),
            Node::new(1000, 1000, 0o750),
            None,
        );
        self.put(
            self.root.join("run/systemd/system"),
            Node::new(0, 0, 0o755),
            None,
        );
        for dir in [
            "var/backups",
            "etc/default",
            "etc/sudoers.d",
            "etc/systemd/system",
        ] {
            self.put(self.root.join(dir), Node::new(0, 0, 0o755), None);
        }
        let file = Node::new(0, 0, 0o644);
        let program = Node::new(0, 0, 0o755);
        self.folders_above(&p.program());
        let built = Path::new(env!("CARGO_BIN_EXE_tapectl"));
        if std::fs::hard_link(built, p.program()).is_err() {
            // Another filesystem. A child copies it: this process would hold it
            // open for writing while another test starts a program.
            let copied = Command::new("cp").arg(built).arg(p.program()).status();
            assert!(copied.unwrap().success());
        }
        self.nodes.insert(p.program(), program.clone());
        self.put(p.wrapper(), program.clone(), Some("#!/bin/sh\n"));
        self.put(
            p.tmpfiles_conf(),
            file.clone(),
            Some("d /run/tapectl 0700 tapectl tapectl -\n"),
        );
        for unit in Unit::ALL {
            self.put(p.packaged_service(unit), file.clone(), Some("[Service]\n"));
            self.put(p.packaged_timer(unit), file.clone(), Some("[Timer]\n"));
        }
        self.put(p.age(), program.clone(), Some("age\n"));
        self.put(p.age_keygen(), program, Some("age-keygen\n"));
        let suite = p.rehearsal_suite_dir().join("rehearsal-suite.sh");
        self.put(suite, file, Some("#!/bin/bash\n"));
        // The service user's PATH: tar and the compressors are the real ones,
        // since the program asks tar its version; nothing here runs the rest.
        let bin = self.root.join("bin");
        self.put(&bin, Node::new(0, 0, 0o755), None);
        let path = std::env::var_os("PATH").unwrap();
        for tool in TOOLS.map(|tool| tool.name) {
            let real = std::env::split_paths(&path)
                .map(|dir| dir.join(tool))
                .find(|file| file.is_file())
                .filter(|_| ["tar", "gzip", "xz", "zstd"].contains(&tool));
            match real {
                Some(real) => std::os::unix::fs::symlink(real, bin.join(tool)).unwrap(),
                None => stub::executable(&bin.join(tool), "#!/bin/sh\nexit 0\n"),
            }
        }
        self.adopt(0, 0);
        self.add_drive("scsi-FAKE-nst", 97);
    }

    /// A drive, by a node no machine has: nothing of the machine the test runs
    /// on is ever asked about.
    pub fn add_drive(&mut self, by_id: &str, number: u32) {
        let node = self.root.join(format!("dev/nst{number}"));
        self.put(&node, Node::new(0, TAPE, 0o660), Some(""));
        let link = self.by_id_dir().join(by_id);
        self.folders_above(&link);
        std::os::unix::fs::symlink(format!("../../nst{number}"), link).unwrap();
    }

    pub fn by_id_dir(&self) -> PathBuf {
        self.root.join("dev/tape/by-id")
    }

    /// The caller logs in again: the process has the account's groups.
    pub fn new_login(&mut self) {
        self.login_groups = self.account("op").groups;
    }

    fn account(&self, name: &str) -> Who {
        let account = &self.users[name];
        Who {
            uid: account.uid,
            groups: self
                .groups
                .values()
                .filter(|g| g.members.iter().any(|m| m == name))
                .map(|g| g.gid)
                .chain([account.gid])
                .collect(),
        }
    }

    fn operator(&self) -> Who {
        Who {
            uid: OPERATOR,
            groups: self.login_groups.clone(),
        }
    }

    /// Give every file that a program made since to `uid`.
    fn adopt(&mut self, uid: u32, gid: u32) {
        let mut stack = vec![self.root.clone()];
        self.nodes
            .entry(self.root.clone())
            .or_insert_with(|| Node::new(0, 0, 0o755));
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let (path, meta) = (entry.path(), entry.metadata().unwrap());
                if !self.nodes.contains_key(&path) {
                    let mode = meta.permissions().mode() & 0o777;
                    let node = self.nodes[&dir].child(uid, gid, mode, meta.is_dir());
                    self.nodes.insert(path.clone(), node);
                }
                if meta.is_dir() {
                    stack.push(path);
                }
            }
        }
        self.nodes.retain(|path, _| path.symlink_metadata().is_ok());
    }

    /// The path a name comes to, links followed.
    fn real(&self, path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }

    fn node(&self, path: &Path) -> Node {
        self.nodes
            .get(&self.real(path))
            .or_else(|| self.nodes.get(path))
            .cloned()
            .unwrap_or_else(|| Node::new(0, 0, 0o755))
    }

    /// acl(5)'s order.
    fn may(&self, who: &Who, path: &Path, want: u8) -> bool {
        let node = self.node(path);
        let mask = node.acl.mask.unwrap_or(7);
        if who.uid == 0 {
            return true;
        }
        if who.uid == node.uid {
            return node.owner & want == want;
        }
        if let Some(bits) = node.acl.users.get(&who.uid) {
            return bits & mask & want == want;
        }
        let mut mine = std::iter::once((&node.gid, &node.group))
            .chain(node.acl.groups.iter())
            .filter(|(gid, _)| who.groups.contains(gid))
            .map(|(_, bits)| *bits)
            .peekable();
        if mine.peek().is_none() {
            return node.other & want == want;
        }
        mine.any(|bits| bits & mask & want == want)
    }

    /// The first folder above `path` that `who` may not enter.
    fn stopped_at(&self, who: &Who, path: &Path) -> Option<PathBuf> {
        let mut above: Vec<&Path> = path.ancestors().skip(1).collect();
        above.reverse();
        above
            .into_iter()
            .find(|dir| dir.is_dir() && !self.may(who, dir, X))
            .map(Path::to_path_buf)
    }

    fn reads(&self, who: &Who, path: &Path) -> bool {
        self.stopped_at(who, path).is_none() && self.may(who, path, R)
    }

    /// `setup-service probe-dir`, by the model.
    fn probe_dir(&self, dir: &Path) -> DirProbe {
        let who = self.account("tapectl");
        let mut parts: Vec<&Path> = dir.ancestors().collect();
        parts.reverse();
        for part in parts {
            if !part.exists() {
                return DirProbe::Missing {
                    first_missing: part.into(),
                };
            }
            if !part.is_dir() {
                return DirProbe::NotAFolder { what: part.into() };
            }
            if part != dir && !self.may(&who, part, X) {
                return DirProbe::NotTraversable {
                    ancestor: part.into(),
                };
            }
        }
        let node = self.node(dir);
        let facts = DirFacts {
            uid: node.uid,
            gid: node.gid,
            mode: node.mode(),
            readable: self.may(&who, dir, R | X),
        };
        if self.may(&who, dir, W | X) {
            DirProbe::Writable(facts)
        } else {
            DirProbe::ReadOnly(facts)
        }
    }

    /// Count a change, and stop the machine when it is time.
    fn change(&mut self, argv: &[String]) -> Result<(), HostError> {
        assert!(!self.dry_run, "a dry run ran `{}`", display_line(argv));
        match &mut self.changes_left {
            Some(0) => Err(gone(argv)),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn within(&self, path: &str) -> PathBuf {
        let path = PathBuf::from(path);
        assert!(
            path.starts_with(&self.root),
            "{} is outside the test's folder",
            path.display()
        );
        path
    }

    // ── Root's commands ──────────────────────────────────────────────────

    fn run_root(&mut self, argv: &[&str]) -> Output {
        let not_known = || -> ! { panic!("root has no such command here: {argv:?}") };
        match argv {
            ["mkdir", "-m", mode, dir] => {
                let dir = self.within(dir);
                let parent = dir.parent().unwrap().to_path_buf();
                if !parent.is_dir() || dir.exists() {
                    return Output::exited(1, "");
                }
                std::fs::create_dir(&dir).unwrap();
                let mode = u32::from_str_radix(mode, 8).unwrap();
                let node = self.node(&parent).child(0, 0, mode, true);
                self.nodes.insert(dir, node);
            }
            ["install", "-d", "-m", mode, "-o", owner, "-g", group, dir] => {
                let dir = self.within(dir);
                self.folders_above(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let (uid, gid) = (self.users[*owner].uid, self.groups[*group].gid);
                let mode = u32::from_str_radix(mode, 8).unwrap();
                self.nodes.insert(dir, Node::new(uid, gid, mode));
            }
            ["chown", who, dir] => {
                let (owner, group) = who.split_once(':').unwrap();
                let (uid, gid) = (self.users[owner].uid, self.groups[group].gid);
                let dir = self.within(dir);
                let node = self.nodes.get_mut(&dir).expect("chown of what is there");
                (node.uid, node.gid) = (uid, gid);
            }
            ["chmod", mode, dir] => {
                let mode = u32::from_str_radix(mode, 8).unwrap();
                let dir = self.within(dir);
                self.nodes
                    .get_mut(&dir)
                    .expect("chmod of what is there")
                    .chmod(mode);
            }
            ["rm", rest @ ..] => {
                let file = self.within(rest.last().unwrap());
                let there = std::fs::remove_file(&file).is_ok();
                self.nodes.remove(&file);
                return Output::exited(i32::from(!there && !rest.contains(&"-f")), "");
            }
            ["usermod", "-aG", group, login] => {
                let members = &mut self.groups.get_mut(*group).expect("a group").members;
                assert!(self.users.contains_key(*login));
                if !members.iter().any(|m| m == login) {
                    members.push(login.to_string());
                }
            }
            ["setfacl", rest @ ..] => self.setfacl(rest),
            ["runuser", "-u", "tapectl", "--", "setfacl", rest @ ..] => {
                let dir = self.within(rest.last().unwrap());
                assert_eq!(
                    self.node(&dir).uid,
                    SERVICE,
                    "setfacl by another than its owner"
                );
                self.setfacl(rest);
            }
            ["find", dir, rest @ ..] => {
                let at = rest
                    .iter()
                    .position(|w| *w == "-exec")
                    .unwrap_or_else(|| not_known());
                let found = self.find(dir, &rest[..at]);
                let ["setfacl", command @ .., "{}", "+"] = &rest[at + 1..] else {
                    not_known()
                };
                for path in found {
                    let mut command = command.to_vec();
                    let path = path.to_string_lossy();
                    command.push(&path);
                    self.setfacl(&command);
                }
            }
            ["systemctl", "daemon-reload"] => self.reload_owed = false,
            ["systemctl", "enable", "--now", timers @ ..] => {
                for timer in timers {
                    self.enabled.insert(timer.to_string());
                    self.active.insert(timer.to_string());
                }
            }
            ["systemctl", "start", timers @ ..] => {
                self.active.extend(timers.iter().map(|t| t.to_string()));
            }
            _ => not_known(),
        }
        Output::ok("")
    }

    fn find(&self, dir: &str, tests: &[&str]) -> Vec<PathBuf> {
        let dir = self.within(dir);
        let number = |flag: &str| -> Option<usize> {
            let at = tests.iter().position(|w| *w == flag)?;
            Some(tests[at + 1].parse().unwrap())
        };
        let (min, max) = (number("-mindepth").unwrap_or(0), number("-maxdepth"));
        let folders = tests.contains(&"d");
        let mut found = Vec::new();
        let mut level = vec![dir];
        for depth in 0.. {
            if depth >= min {
                found.extend(level.iter().filter(|p| !folders || p.is_dir()).cloned());
            }
            if max.is_some_and(|max| depth >= max) || level.is_empty() {
                break;
            }
            level = level
                .iter()
                .filter(|p| p.is_dir() && !p.is_symlink())
                .flat_map(|p| std::fs::read_dir(p).unwrap())
                .map(|entry| entry.unwrap().path())
                .collect();
        }
        found.sort();
        found
    }

    fn setfacl(&mut self, argv: &[&str]) {
        let (mut deep, mut default, mut keep_mask) = (false, false, false);
        let mut specs = Vec::new();
        let mut paths = Vec::new();
        let mut words = argv.iter();
        while let Some(word) = words.next() {
            match *word {
                "-R" => deep = true,
                "-P" => {}
                "-d" => default = true,
                "-n" => keep_mask = true,
                "-m" => specs = words.next().unwrap().split(',').collect(),
                path => paths.push(self.within(path)),
            }
        }
        assert!(!specs.is_empty() && !paths.is_empty(), "setfacl {argv:?}");
        for path in paths {
            let all = match deep {
                true => self.find(&path.to_string_lossy(), &[]),
                false => vec![path],
            };
            for path in all {
                assert!(
                    path.symlink_metadata().is_ok(),
                    "{} is not there",
                    path.display()
                );
                let is_dir = path.is_dir();
                if path.is_symlink() || (default && !is_dir) {
                    continue;
                }
                self.set_entries(&path, &specs, default, keep_mask, is_dir);
            }
        }
    }

    fn set_entries(&mut self, path: &Path, specs: &[&str], default: bool, keep: bool, dir: bool) {
        let ids = |kind: &str, name: &str| match kind {
            "u" => self.users[name].uid,
            _ => self.groups[name].gid,
        };
        let mut node = self.nodes[path].clone();
        let runs = dir || (node.owner | node.group | node.other) & X != 0;
        let (group, entries) = if default {
            let (owner, group, other) = (node.owner, node.group, node.other);
            let own = node
                .default
                .get_or_insert_with(|| (owner, group, other, Entries::default()));
            (own.1, &mut own.3)
        } else {
            (node.group, &mut node.acl)
        };
        let mut mask_given = false;
        for spec in specs {
            let parts: Vec<&str> = spec.split(':').collect();
            let [kind, name, may] = parts[..] else {
                panic!("setfacl entry {spec}")
            };
            let bits = may.chars().fold(0, |bits, c| {
                bits | match c {
                    'r' => R,
                    'w' => W,
                    'x' => X,
                    'X' if runs => X,
                    'X' => 0,
                    c => panic!("setfacl right {c}"),
                }
            });
            match kind {
                "u" => drop(entries.users.insert(ids("u", name), bits)),
                "g" => drop(entries.groups.insert(ids("g", name), bits)),
                "m" => {
                    entries.mask = Some(bits);
                    mask_given = true;
                }
                kind => panic!("setfacl entry {kind}"),
            }
        }
        let kept = keep && entries.mask.is_some();
        if !(mask_given || kept) {
            let named = entries.users.values().chain(entries.groups.values());
            entries.mask = Some(named.fold(group, |all, bits| all | bits));
        }
        self.nodes.insert(path.to_path_buf(), node);
    }

    fn getfacl(&self, path: &Path, numbers: bool, header: bool) -> String {
        let node = self.node(path);
        let user = |uid: &u32| match self.users.values().find(|u| u.uid == *uid) {
            Some(user) if !numbers => user.name.clone(),
            _ => uid.to_string(),
        };
        let group = |gid: &u32| match self.groups.values().find(|g| g.gid == *gid) {
            Some(group) if !numbers => group.name.clone(),
            _ => gid.to_string(),
        };
        let mut text = String::new();
        if header {
            let (path, uid, gid) = (path.display(), user(&node.uid), group(&node.gid));
            text += &format!("# file: {path}\n# owner: {uid}\n# group: {gid}\n");
        }
        let mut list = |prefix: &str, own: (u8, u8, u8), acl: &Entries| {
            let masked = |bits: u8| match acl.mask {
                Some(mask) if bits & mask != bits => {
                    format!("{}\t#effective:{}", rwx(bits), rwx(bits & mask))
                }
                _ => rwx(bits),
            };
            text += &format!("{prefix}user::{}\n", rwx(own.0));
            for (uid, bits) in &acl.users {
                text += &format!("{prefix}user:{}:{}\n", user(uid), masked(*bits));
            }
            text += &format!("{prefix}group::{}\n", masked(own.1));
            for (gid, bits) in &acl.groups {
                text += &format!("{prefix}group:{}:{}\n", group(gid), masked(*bits));
            }
            if let Some(mask) = acl.mask {
                text += &format!("{prefix}mask::{}\n", rwx(mask));
            }
            text += &format!("{prefix}other::{}\n", rwx(own.2));
        };
        list("", (node.owner, node.group, node.other), &node.acl);
        if let Some((owner, group, other, acl)) = &node.default {
            list("default:", (*owner, *group, *other), acl);
        }
        text + "\n"
    }

    // ── Looks ────────────────────────────────────────────────────────────

    fn run_look(&self, who: &Who, argv: &[&str]) -> Output {
        let reaches = |path: &str| self.stopped_at(who, Path::new(path)).is_none();
        match argv {
            ["findmnt", "-n", "-r", "-o", "TARGET,SOURCE,MAJ:MIN"] => Output::ok(
                self.mounts
                    .iter()
                    .map(|(at, from, number)| format!("{} {from} {number}\n", at.display()))
                    .collect::<String>(),
            ),
            ["lsblk", "-s", "-n", "-r", "-o", "NAME,TYPE", source] => {
                let disks = &self.disks[*source];
                let name = source.rsplit('/').next().unwrap();
                let lines: String = disks.iter().map(|d| format!("{d} disk\n")).collect();
                Output::ok(format!("{name} part\n{lines}"))
            }
            ["getent", "group", id] => {
                let named = |g: &&GroupEntry| g.name == *id || g.gid.to_string() == *id;
                match self.groups.values().find(named) {
                    Some(g) => {
                        Output::ok(format!("{}:x:{}:{}\n", g.name, g.gid, g.members.join(",")))
                    }
                    None => Output::exited(2, ""),
                }
            }
            ["id", "-G", login] => {
                let groups = self.account(login).groups;
                let ids: Vec<String> = groups.iter().map(u32::to_string).collect();
                Output::ok(ids.join(" ") + "\n")
            }
            ["readlink", "-e", path] => match Path::new(path).canonicalize() {
                Ok(real) if reaches(path) => Output::ok(format!("{}\n", real.display())),
                _ => Output::exited(1, ""),
            },
            ["sha256sum", files @ ..] => {
                let mut text = String::new();
                for file in files {
                    let path = Path::new(file);
                    if !self.reads(who, path) || !path.is_file() {
                        return Output::exited(1, text);
                    }
                    let sum = if path == self.places.age() {
                        HEIR_AGE.age_sha256.to_string()
                    } else if path == self.places.age_keygen() {
                        HEIR_AGE.keygen_sha256.to_string()
                    } else {
                        tapectl::crypto::heir_age::sha256_of_file(path).unwrap()
                    };
                    text += &format!("{sum}  {file}\n");
                }
                Output::ok(text)
            }
            ["systemctl", "is-enabled", timer] => {
                if !self.places.packaged_unit_dir().join(timer).is_file() {
                    return Output::exited(4, "not-found\n");
                }
                match self.enabled.contains(*timer) {
                    true => Output::ok("enabled\n"),
                    false => Output::exited(1, "disabled\n"),
                }
            }
            ["systemctl", "is-active", timer] => match self.active.contains(*timer) {
                true => Output::ok("active\n"),
                false => Output::exited(3, "inactive\n"),
            },
            ["systemctl", "show", rest @ ..] => {
                let owed = if self.reload_owed { "yes" } else { "no" };
                match rest {
                    ["-p", "NeedDaemonReload", _] => {
                        Output::ok(format!("NeedDaemonReload={owed}\n"))
                    }
                    ["--property=NeedDaemonReload", "--value", units @ ..] => {
                        Output::ok(vec![format!("{owed}\n"); units.len()].join("\n"))
                    }
                    _ => panic!("systemctl show {rest:?}"),
                }
            }
            ["stat", "-c", "%n", paths @ ..] => self.stats(who, paths, |path, _| path.to_string()),
            ["stat", "-c", "%f %u %g %n", paths @ ..] => self.stats(who, paths, |path, node| {
                format!("{:x} {} {} {path}", self.raw_mode(path), node.uid, node.gid)
            }),
            ["stat", "-c", "%f", "--", paths @ ..] => {
                self.stats(who, paths, |path, _| format!("{:x}", self.raw_mode(path)))
            }
            ["stat", "-L", "-c", "%u %g %a", "--", path] => self.stats(who, &[path], |_, node| {
                format!("{} {} {:o}", node.uid, node.gid, node.mode())
            }),
            ["cat", file] => match std::fs::read_to_string(file) {
                Ok(text) if self.reads(who, Path::new(file)) => Output::ok(text),
                _ => Output::exited(1, ""),
            },
            ["ls", rest @ ..] => {
                let dir = Path::new(rest.last().unwrap());
                if dir.is_file() && self.stopped_at(who, dir).is_none() {
                    return Output::ok(format!("{}\n", dir.display()));
                }
                if !self.reads(who, dir) || !dir.is_dir() {
                    return Output::exited(2, "");
                }
                let mut names: Vec<String> = std::fs::read_dir(dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap() + "\n")
                    .collect();
                names.sort();
                Output::ok(names.concat())
            }
            ["getfacl", "-p", "-n", dirs @ ..] => {
                if !dirs
                    .iter()
                    .all(|dir| reaches(dir) && Path::new(dir).exists())
                {
                    return Output::exited(1, "");
                }
                let text = |dir: &&str| self.getfacl(Path::new(dir), true, true);
                Output::ok(dirs.iter().map(text).collect::<String>())
            }
            ["getfacl", "-cp", "--", dirs @ ..] => {
                let text = |dir: &&str| self.getfacl(Path::new(dir), false, false);
                Output::ok(dirs.iter().map(text).collect::<String>())
            }
            ["getfacl", "-R", "-P", "-s", "-p", "--", dir] => Output::ok(
                self.find(dir, &[])
                    .iter()
                    .filter(|path| {
                        let node = self.node(path);
                        node.acl != Entries::default() || node.default.is_some()
                    })
                    .map(|path| self.getfacl(path, false, true))
                    .collect::<String>(),
            ),
            ["find", dir, "-maxdepth", "0", "-empty"] => {
                let mut there = std::fs::read_dir(dir).unwrap();
                Output::ok(match there.next() {
                    None => format!("{dir}\n"),
                    Some(_) => String::new(),
                })
            }
            ["find", dir, tests @ .., "-print0"] => Output::ok(
                self.find(dir, tests)
                    .iter()
                    .map(|path| format!("{}\0", path.display()))
                    .collect::<String>(),
            ),
            _ => panic!("no such look here: {argv:?}"),
        }
    }

    fn stats(&self, who: &Who, paths: &[&str], line: impl Fn(&str, Node) -> String) -> Output {
        let mut text = String::new();
        let mut status = 0;
        for path in paths {
            let there = Path::new(path).symlink_metadata().is_ok();
            if there && self.stopped_at(who, Path::new(path)).is_none() {
                text += &(line(path, self.node(Path::new(path))) + "\n");
            } else {
                status = 1;
            }
        }
        Output::exited(status, text)
    }

    fn raw_mode(&self, path: &str) -> u32 {
        let meta = Path::new(path).symlink_metadata().unwrap();
        if meta.is_symlink() {
            return 0o120777;
        }
        let kind = if meta.is_dir() { 0o040000 } else { 0o100000 };
        kind | self.node(Path::new(path)).mode()
    }

    // ── tapectl ──────────────────────────────────────────────────────────

    /// The program, on this host's archive, with nothing of the test's own
    /// environment.
    pub fn tapectl(&self, args: &[&str]) -> Command {
        let config = self.places.config_file();
        let mut command = Command::new(self.places.program());
        command
            .env_clear()
            .env("PATH", self.root.join("bin"))
            .env("HOME", self.places.default_state_dir())
            .env("TAPECTL_SYSTEM_ROOT", &self.root)
            .env("TAPECTL_SYSTEM_CONFIG", &config)
            .env("TAPECTL_HOME_POINTER", self.places.old_pointer())
            .arg("--config")
            .arg(&config)
            .args(args);
        command
    }

    fn held_to_clap(&self, args: &[&str]) {
        let config = self.places.config_file();
        let config = config.to_string_lossy().into_owned();
        let line = ["tapectl", "--config", &config];
        if let Err(e) = Cli::try_parse_from(line.iter().chain(args)) {
            if e.exit_code() != 0 {
                panic!("clap has no `{}`: {e}", args.join(" "));
            }
        }
    }

    /// The archive's folders are the service user's to write: the program
    /// runs here as the owner of everything, and would not notice.
    fn the_service_user_may(&self) {
        let who = self.account("tapectl");
        let config = self.places.config_file();
        let Ok(text) = std::fs::read_to_string(&config) else {
            return;
        };
        assert!(self.reads(&who, &config), "tapectl cannot read its config");
        let table: toml::Table = text.parse().unwrap();
        let Some(paths) = table.get("paths").and_then(|p| p.as_table()) else {
            return;
        };
        for dir in paths.values().filter_map(|v| v.as_str()) {
            let probe = self.probe_dir(Path::new(dir));
            assert!(matches!(probe, DirProbe::Writable(_)), "{dir}: {probe:?}");
        }
    }

    fn run_tapectl(&mut self, args: &[&str], input: Option<&str>) -> Output {
        self.the_service_user_may();
        let mut child = self
            .tapectl(args)
            .stdin(match input {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(text) = input {
            use std::io::Write;
            let mut pipe = child.stdin.take().unwrap();
            pipe.write_all(text.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        // Shown when the test fails.
        println!("{}", String::from_utf8_lossy(&out.stderr));
        self.adopt(SERVICE, SERVICE);
        Output::exited(
            out.status.code().expect("it was not killed"),
            String::from_utf8_lossy(&out.stdout),
        )
    }

    /// The state folder config.toml names.
    pub fn state_dir(&self) -> PathBuf {
        let text = std::fs::read_to_string(self.places.config_file()).unwrap();
        let table: toml::Table = text.parse().unwrap();
        table["paths"]["state"].as_str().unwrap().into()
    }

    fn service_run(&mut self, args: &[&str], input: Option<&str>) -> Result<Output, HostError> {
        self.held_to_clap(args);
        let argv = strings(args);
        self.ran.push(Ran::Service(argv.clone()));
        if only_reads(args) {
            match args {
                ["setup-service", "probe-dir", dir] => {
                    return Ok(Output::ok(self.probe_dir(Path::new(dir)).to_json()))
                }
                ["setup-service", "probe-device", node] => {
                    let real = self.real(Path::new(node));
                    let who = self.account("tapectl");
                    let (there, node) = (real.exists(), self.node(&real));
                    let probe = if !there {
                        DeviceProbe::Missing
                    } else if self.may(&who, &real, R | W) {
                        DeviceProbe::Usable
                    } else {
                        DeviceProbe::NoAccess {
                            uid: node.uid,
                            gid: node.gid,
                            mode: node.mode(),
                        }
                    };
                    return Ok(Output::ok(probe.to_json()));
                }
                _ => {}
            }
            return Ok(self.run_tapectl(args, input));
        }
        // The log is written whatever is changed.
        if args != ["setup-service", "log"] {
            self.change(&argv)?;
        } else if self.changes_left == Some(0) {
            return Err(gone(&argv));
        }
        // The pinned age is not in a test's reach: the kit is made without it.
        if let ["key", "escrow-kit", dir, "--age-dir", _] = args {
            return Ok(self.run_tapectl(&["key", "escrow-kit", dir, "--without-age"], input));
        }
        Ok(self.run_tapectl(args, input))
    }

    /// What `tapectl rehearse` leaves when the suite is green: the record, as
    /// the program writes it.
    fn rehearse(&mut self, args: &[&str]) {
        let serial = args
            .iter()
            .position(|w| *w == "--serial")
            .map(|at| args[at + 1]);
        let program = self.places.program();
        let sum = tapectl::crypto::heir_age::sha256_of_file(&program).unwrap();
        let file = rehearsal_record_file(&self.state_dir(), &sum);
        let record = RehearsalRecord {
            at: "2026-12-28T00:00:00Z".into(),
            serial: serial.unwrap_or("typed").into(),
            version: tapectl::rehearse::program_version(),
            host: tapectl::rehearse::host_name(),
        };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, record.to_text()).unwrap();
        self.adopt(SERVICE, SERVICE);
    }

    /// Everything on the host but the logs and SQLite's own side files:
    /// whose each file is, and what is in it. The catalog is its rows.
    pub fn whole(&self) -> BTreeMap<String, String> {
        let mut all = BTreeMap::new();
        for (path, node) in &self.nodes {
            let name = path.strip_prefix(&self.root).unwrap().display().to_string();
            let beside = ["-wal", "-shm", ".log"]
                .iter()
                .any(|end| name.ends_with(end));
            if beside || path.is_symlink() {
                continue;
            }
            let content = if path.is_dir() {
                String::new()
            } else if name.ends_with(".db") {
                rows(path)
            } else {
                tapectl::crypto::heir_age::sha256_of_file(path).unwrap()
            };
            let (mode, acl) = (node.mode(), self.getfacl(path, false, true));
            all.insert(name, format!("{mode:o}\n{acl}{content}"));
        }
        for group in self.groups.values() {
            all.insert(format!("group {}", group.name), group.members.join(","));
        }
        let on = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(",");
        all.insert("enabled".into(), on(&self.enabled));
        all.insert("active".into(), on(&self.active));
        all.insert("reload owed".into(), self.reload_owed.to_string());
        all
    }

    /// What was run that is no look.
    pub fn changes(&self) -> Vec<String> {
        self.ran
            .iter()
            .filter_map(|ran| match ran {
                Ran::Look(_) => None,
                Ran::Root(argv) => Some(display_line(argv)),
                Ran::Install(dest, _) => Some(format!("install {}", dest.display())),
                Ran::Service(args) => {
                    let words: Vec<&str> = args.iter().map(String::as_str).collect();
                    (!only_reads(&words)).then(|| format!("tapectl {}", display_line(args)))
                }
                Ran::Operator(args) => Some(format!("operator: tapectl {}", display_line(args))),
            })
            .filter(|line| line != "tapectl setup-service log")
            .collect()
    }
}

/// Every row of every table of the catalog at `path`.
pub fn rows(path: &Path) -> String {
    let conn = rusqlite::Connection::open(path).unwrap();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut text = String::new();
    for table in tables {
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let columns = statement.column_count();
        let mut found = statement.query([]).unwrap();
        while let Some(row) = found.next().unwrap() {
            let cells: Vec<String> = (0..columns)
                .map(|i| format!("{:?}", row.get_ref(i).unwrap()))
                .collect();
            text += &format!("{table}: {}\n", cells.join(" | "));
        }
    }
    text
}

impl Host for SimHost {
    fn non_interactive(&self) -> bool {
        self.yes
    }

    fn places(&self) -> &SystemPlaces {
        &self.places
    }

    fn root(&mut self, argv: &[&str], _why: &str) -> Result<Output, HostError> {
        let words = strings(argv);
        self.transcript.say(&format!("+ {}", self.root_line(argv)));
        self.change(&words)?;
        self.ran.push(Ran::Root(words));
        Ok(self.run_root(argv))
    }

    fn root_look(&mut self, argv: &[&str], _why: &str) -> Result<Output, HostError> {
        assert!(only_looks(argv), "not a look: {argv:?}");
        self.ran.push(Ran::Look(strings(argv)));
        let who = Who {
            uid: 0,
            groups: [0].into(),
        };
        Ok(self.run_look(&who, argv))
    }

    fn root_install(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
    ) -> Result<(), HostError> {
        let line = self.install_line(dest, mode, owner, group);
        self.transcript.say(&format!("+ {line}"));
        self.change(std::slice::from_ref(&line))?;
        let name = self.within(&dest.to_string_lossy());
        if !name.parent().unwrap().is_dir() {
            return Err(HostError::InstallFailed { line, status: 1 });
        }
        self.ran.push(Ran::Install(dest.into(), content.into()));
        std::fs::write(&name, content).unwrap();
        if name.starts_with(self.root.join("etc/systemd")) {
            self.reload_owed = true;
        }
        let node = Node::new(self.users[owner].uid, self.groups[group].gid, mode);
        self.nodes.insert(name, node);
        Ok(())
    }

    fn root_install_checked(
        &mut self,
        content: &str,
        dest: &Path,
        mode: u32,
        owner: &str,
        group: &str,
        check: &[&str],
    ) -> Result<(), HostError> {
        assert_eq!(check, ["visudo", "-cf"]);
        self.root_install(content, dest, mode, owner, group)
    }

    fn service(&mut self, args: &[&str]) -> Result<Output, HostError> {
        self.transcript
            .say(&format!("+ {}", self.service_line(args)));
        self.service_run(args, None)
    }

    fn service_input(&mut self, args: &[&str], input: &str) -> Result<Output, HostError> {
        assert!(!self.dry_run, "a dry run ran {args:?}");
        self.service_run(args, Some(input))
    }

    fn service_terminal(&mut self, args: &[&str]) -> Result<i32, HostError> {
        self.transcript
            .say(&format!("+ {}", self.service_line(args)));
        Ok(self.service_run(args, None)?.status)
    }

    fn operator_terminal(
        &mut self,
        args: &[&str],
        new_login: Option<&Login>,
    ) -> Result<i32, HostError> {
        self.transcript
            .say(&format!("+ {}", self.operator_line(args, new_login)));
        self.held_to_clap(args);
        self.change(&strings(args))?;
        self.ran.push(Ran::Operator(strings(args)));
        let who = match new_login {
            Some(login) => self.account(login.as_str()),
            None => self.operator(),
        };
        if !self.reads(&who, &self.places.config_file()) {
            return Ok(70);
        }
        if args[0] == "rehearse" {
            self.rehearse(args);
            return Ok(0);
        }
        Ok(self.run_tapectl(args, None).status)
    }

    fn stderr_is_terminal(&self) -> bool {
        true
    }

    fn look(&mut self, argv: &[&str]) -> Result<Output, HostError> {
        self.ran.push(Ran::Look(strings(argv)));
        Ok(self.run_look(&self.operator(), argv))
    }

    fn stat(&self, path: &Path) -> Result<Option<FileStat>, HostError> {
        if self.stopped_at(&self.operator(), path).is_some() {
            return Err(HostError::CannotTell {
                path: path.into(),
                source: std::io::ErrorKind::PermissionDenied.into(),
            });
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return Ok(None);
        };
        let node = self.node(path);
        let kind = if meta.is_dir() {
            FileKind::Dir
        } else if self.real(path).starts_with(self.root.join("dev")) {
            FileKind::CharDevice
        } else {
            FileKind::File
        };
        Ok(Some(FileStat {
            kind,
            uid: node.uid,
            gid: node.gid,
            mode: node.mode(),
            symlink: path.is_symlink(),
        }))
    }

    fn read(&self, path: &Path) -> Option<String> {
        self.reads(&self.operator(), path)
            .then(|| std::fs::read_to_string(path).ok())?
    }

    fn user(&self, name: &str) -> Option<Account> {
        self.users.get(name).cloned()
    }

    fn group(&self, name: &str) -> Option<GroupEntry> {
        self.groups.get(name).cloned()
    }

    fn which(&self, tool: &str) -> Option<PathBuf> {
        Some(PathBuf::from("/usr/bin").join(tool))
    }

    fn same_filesystem(&self, a: &Path, b: &Path) -> Option<bool> {
        let on = |path: &Path| {
            self.mounts
                .iter()
                .filter(|(at, _, _)| path.starts_with(at))
                .max_by_key(|(at, _, _)| at.components().count())
                .map(|(_, _, number)| number.clone())
        };
        Some(on(a)? == on(b)?)
    }
}
