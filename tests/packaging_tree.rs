//! The package and the tarball `packaging/build.sh` makes, read back
//! (docs/design/v2.6-install-plan.md 3.2 and 4.1, task T2.3), and the
//! tarball's `install.sh` and `uninstall.sh` run against a temporary root
//! (T2.2).
//!
//! They are built from a stub program: it says the right version and hands
//! `completions` to the built tapectl, so the completion is the real one and no
//! debug program is compressed. The `age` pair is two stand-in files whose
//! sha256s are in a pins file of the test's own, which `build.sh` reads through
//! `TAPECTL_BUILD_AGE_PINS`.
//!
//! No root and no network. Without `dpkg-deb` every test here skips, loudly.

#[path = "common/stub.rs"]
mod stub;
#[path = "common/suite_files.rs"]
mod suite_files;

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use tapectl::crypto::heir_age::{sha256_of_file, HEIR_AGE};
use tempfile::TempDir;

/// A release whose notes this tree has.
const V: &str = "2.5.0";
const DEB: &str = "tapectl_2.5.0_amd64.deb";
const TAR: &str = "tapectl-2.5.0-x86_64-linux.tar.gz";
const TOP: &str = "tapectl-2.5.0-x86_64-linux";

/// Every file of the package but the three kinds one a source file: the man
/// pages, the release notes and the example answers files. `true`: 0755.
const FILES: [(&str, bool); 31] = [
    ("usr/bin/tapectl", true),
    ("usr/bin/tapectl-op", true),
    ("usr/lib/systemd/system/tapectl-audit.service", false),
    ("usr/lib/systemd/system/tapectl-audit.timer", false),
    ("usr/lib/systemd/system/tapectl-backup.service", false),
    ("usr/lib/systemd/system/tapectl-backup.timer", false),
    ("usr/lib/systemd/system/tapectl-drive-poll.service", false),
    ("usr/lib/systemd/system/tapectl-drive-poll.timer", false),
    ("usr/lib/tapectl/age", true),
    ("usr/lib/tapectl/age-LICENSE", false),
    ("usr/lib/tapectl/age-keygen", true),
    ("usr/lib/tapectl/rehearsal/lib/tape-lock.sh", false),
    ("usr/lib/tapectl/rehearsal/lifecycle-suite.sh", true),
    ("usr/lib/tapectl/rehearsal/mhvtl-device.sh", true),
    ("usr/lib/tapectl/tapectl-scheduled-audit.sh", true),
    ("usr/lib/tapectl/tapectl-scheduled-backup.sh", true),
    ("usr/lib/tapectl/tapectl-scheduled-drive-poll.sh", true),
    ("usr/lib/tmpfiles.d/tapectl.conf", false),
    ("usr/share/bash-completion/completions/tapectl", false),
    ("usr/share/bash-completion/completions/tapectl-op", false),
    ("usr/share/doc/tapectl/LICENSE", false),
    ("usr/share/tapectl/build-gnu-tar.sh", true),
    ("usr/share/doc/tapectl/configuration.md", false),
    ("usr/share/doc/tapectl/install.md", false),
    ("usr/share/doc/tapectl/keys-and-recovery.md", false),
    ("usr/share/doc/tapectl/operator-guide.md", false),
    // One of each kind that follows its source folder, so an empty folder
    // cannot pass.
    ("usr/share/man/man1/tapectl.1.gz", false),
    ("usr/share/man/man1/tapectl-volume-write.1.gz", false),
    ("usr/share/man/man1/tapectl-status.1.gz", false),
    ("usr/share/tapectl/releases/2.0.0.md", false),
    ("usr/share/tapectl/releases/2.5.0.md", false),
];

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

fn text(o: &[u8]) -> String {
    String::from_utf8_lossy(o).into_owned()
}

fn run(program: &str, args: &[&str]) -> String {
    let o = Command::new(program).args(args).output().unwrap();
    assert!(o.status.success(), "{program} {args:?}: {o:?}");
    text(&o.stdout)
}

/// What a build takes: a stub program, a stand-in age pair and its pins.
struct Inputs {
    dir: TempDir,
}

impl Inputs {
    fn new(version_line: &str) -> Inputs {
        let i = Inputs {
            dir: TempDir::new().unwrap(),
        };
        stub::executable(
            &i.at("tapectl"),
            &format!(
                "#!/bin/sh\n[ \"$1\" != --version ] || {{ echo '{version_line}'; exit 0; }}\n\
                 [ \"$1\" = completions ] || exit 9\n\
                 exec '{}' \"$@\"\n",
                env!("CARGO_BIN_EXE_tapectl")
            ),
        );
        std::fs::create_dir(i.at("age-dir")).unwrap();
        std::fs::write(i.at("age-dir/age"), "stand-in age\n").unwrap();
        std::fs::write(i.at("age-dir/age-keygen"), "stand-in age-keygen\n").unwrap();
        let sha = |f: &str| sha256_of_file(&i.at(f)).unwrap();
        i.pins(&sha("age-dir/age"), &sha("age-dir/age-keygen"), "0");
        i
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// The pins, spelled as `heir_age.rs` spells them.
    fn pins(&self, age: &str, keygen: &str, tarball: &str) {
        std::fs::write(
            self.at("pins.rs"),
            format!(
                "pub struct AgePins {{ pub age_sha256: &'a str }}\n\
                 pub const HEIR_AGE: AgePins<'static> = AgePins {{\n    tarball_url:\n        \
                 \"https://example.invalid/age.tar.gz\",\n    tarball_sha256: \"{tarball}\",\n    \
                 age_sha256: \"{age}\",\n    keygen_sha256: \"{keygen}\",\n    \
                 license_sha256: \"{}\",\n}};\n",
                HEIR_AGE.license_sha256
            ),
        )
        .unwrap();
    }

    fn command(&self, version: &str) -> Command {
        let mut c = Command::new("bash");
        c.arg(repo().join("packaging/build.sh"))
            .arg("--binary")
            .arg(self.at("tapectl"))
            .args(["--version", version, "--out"])
            .arg(self.at("out"))
            .env("TAPECTL_BUILD_AGE_PINS", self.at("pins.rs"))
            .env("SOURCE_DATE_EPOCH", "1700000000")
            .current_dir(self.dir.path());
        c
    }

    fn build(&self, version: &str) -> Output {
        self.command(version)
            .arg("--age-dir")
            .arg(self.at("age-dir"))
            .output()
            .unwrap()
    }
}

struct Built {
    inputs: Inputs,
    stdout: String,
}

impl Built {
    fn out(&self, name: &str) -> String {
        self.inputs.at("out").join(name).display().to_string()
    }
    /// A folder the package's files, and one the tarball, are unpacked in.
    fn deb_tree(&self) -> PathBuf {
        self.inputs.at("deb")
    }
    fn tar_tree(&self) -> PathBuf {
        self.inputs.at("tar").join(TOP)
    }
}

/// One build for the whole file; `None`, loudly, without `dpkg-deb`.
fn built() -> Option<&'static Built> {
    static BUILT: OnceLock<Option<Built>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            if !on_path("dpkg-deb") {
                eprintln!("SKIPPED: `dpkg-deb` is not on PATH: NO PACKAGE WAS BUILT OR READ");
                return None;
            }
            let inputs = Inputs::new("tapectl 2.5.0 (v2.5.0, 2026-12-20)");
            let o = inputs.build(V);
            assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
            let b = Built {
                inputs,
                stdout: text(&o.stdout),
            };
            run(
                "dpkg-deb",
                &["-x", &b.out(DEB), b.deb_tree().to_str().unwrap()],
            );
            let tar = b.inputs.at("tar");
            std::fs::create_dir(&tar).unwrap();
            run("tar", &["-xzf", &b.out(TAR), "-C", tar.to_str().unwrap()]);
            Some(b)
        })
        .as_ref()
}

/// The files of `dir` in the repository with this extension.
fn sources(dir: &str, extension: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(repo().join(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(extension))
        .collect();
    v.sort();
    v
}

fn expected() -> BTreeSet<(String, bool)> {
    let mut want: BTreeSet<(String, bool)> =
        FILES.iter().map(|(p, x)| (p.to_string(), *x)).collect();
    for f in sources("docs/man", ".1") {
        want.insert((format!("usr/share/man/man1/{f}.gz"), false));
    }
    for f in sources("docs/releases", ".md") {
        want.insert((format!("usr/share/tapectl/releases/{f}"), false));
    }
    for f in sources("contrib/hosts", ".toml") {
        want.insert((format!("usr/share/tapectl/hosts/{f}"), false));
    }
    want
}

/// `(mode, owner, path)` of each line of a tar listing, the path without `./`.
fn listing(text: &str) -> Vec<(String, String, String)> {
    text.lines()
        .map(|l| {
            let w: Vec<_> = l.split_whitespace().collect();
            let path = w[5..].join(" ");
            let path = path.strip_prefix("./").unwrap_or(&path).to_string();
            (w[0].to_string(), w[1].to_string(), path)
        })
        .collect()
}

/// The regular files of a listing, and that the rest are folders of 0755.
fn files_of(list: &[(String, String, String)]) -> BTreeSet<(String, bool)> {
    let mut files = BTreeSet::new();
    for (mode, _, path) in list {
        match mode.as_str() {
            "drwxr-xr-x" => {}
            "-rwxr-xr-x" => assert!(files.insert((path.clone(), true))),
            "-rw-r--r--" => assert!(files.insert((path.clone(), false))),
            other => panic!("{path}: mode {other}"),
        }
    }
    files
}

#[test]
fn the_package_holds_exactly_the_files_of_the_layout_and_all_are_roots() {
    let Some(b) = built() else { return };
    let list = listing(&run("dpkg-deb", &["-c", &b.out(DEB)]));
    assert_eq!(files_of(&list), expected());
    for (_, owner, path) in &list {
        assert_eq!(owner, "root/root", "{path}");
        assert!(!path.contains("sudoers") && !path.contains("limits.d"));
        assert!(path.is_empty() || path.starts_with("usr/"), "{path}");
    }
}

/// A file a unit's `Documentation=` names is in the package itself.
#[test]
fn the_documentation_of_each_unit_is_in_the_package() {
    let Some(b) = built() else { return };
    let units = b.deb_tree().join("usr/lib/systemd/system");
    let mut seen = 0;
    for e in std::fs::read_dir(units).unwrap() {
        let p = e.unwrap().path();
        let unit = std::fs::read_to_string(&p).unwrap();
        for doc in unit
            .lines()
            .filter_map(|l| l.strip_prefix("Documentation="))
        {
            let file = doc.strip_prefix("file:/").expect("a file");
            assert!(b.deb_tree().join(file).is_file(), "{}: {doc}", p.display());
            seen += 1;
        }
    }
    assert_eq!(seen, 6);
}

#[test]
fn the_control_fields_are_the_plans_and_the_compression_is_xz() {
    let Some(b) = built() else { return };
    let field = |f: &str| run("dpkg-deb", &["-f", &b.out(DEB), f]).trim().to_string();
    assert_eq!(field("Package"), "tapectl");
    assert_eq!(field("Version"), V);
    assert_eq!(field("Architecture"), "amd64");
    assert_eq!(
        field("Depends"),
        "tar, mt-st, sg3-utils, acl, attr, gzip, xz-utils, zstd, lsscsi, sudo | sudo-rs, \
         systemd, util-linux, passwd"
    );
    assert_eq!(field("Recommends"), "mtx, python3");
    assert_eq!(
        field("Maintainer"),
        "The tapectl project <tapectl@noreply.invalid>"
    );
    assert!(!field("Description").is_empty());
    assert!(field("Installed-Size").parse::<u64>().unwrap() > 100);

    // The members of the ar archive: Debian 10's dpkg reads xz and no zstd.
    let bytes = std::fs::read(b.out(DEB)).unwrap();
    let mut members = Vec::new();
    let mut at = 8;
    while at + 60 <= bytes.len() {
        let header = std::str::from_utf8(&bytes[at..at + 60]).unwrap();
        members.push(header[..16].trim_end().trim_end_matches('/').to_string());
        let size: usize = header[48..58].trim().parse().unwrap();
        at += 60 + size + size % 2;
    }
    assert_eq!(members, ["debian-binary", "control.tar.xz", "data.tar.xz"]);

    // The four scripts are the repository's, and nothing else is in DEBIAN/.
    let dir = TempDir::new().unwrap();
    let d = dir.path().join("control");
    run("dpkg-deb", &["-e", &b.out(DEB), d.to_str().unwrap()]);
    let names: BTreeSet<String> = std::fs::read_dir(&d)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        names,
        ["control", "postinst", "postrm", "preinst", "prerm"]
            .map(String::from)
            .into()
    );
    for s in ["preinst", "postinst", "prerm", "postrm"] {
        let source = std::fs::read(repo().join("packaging/debian").join(s)).unwrap();
        assert_eq!(std::fs::read(d.join(s)).unwrap(), source, "{s}");
        assert_eq!(
            std::fs::read(b.tar_tree().join("maintainer").join(s)).unwrap(),
            source,
            "the tarball's {s}"
        );
    }
}

/// The guarantees ledger's G26: the package brings every tool of the program's
/// one table, and one setup stops without is a `Depends`. What setup itself
/// runs as root is not in the table: no step looks for it.
#[test]
fn the_control_file_names_the_packages_of_the_programs_table() {
    use tapectl::setup::system::steps::tools::{Need, TOOLS};
    let control = std::fs::read_to_string(repo().join("packaging/debian/control.in")).unwrap();
    let field = |name: &str| -> BTreeSet<&str> {
        let line = control.lines().find_map(|l| l.strip_prefix(name)).unwrap();
        line.split([',', '|']).map(str::trim).collect()
    };
    let (depends, recommends) = (field("Depends: "), field("Recommends: "));
    // What no Debian or Ubuntu host is without: `Essential: yes`, or
    // base-files' own dependency on an awk.
    let base = ["bash", "coreutils", "mawk"];
    for tool in TOOLS {
        let (needed, package) = (tool.need != Need::Rehearsal, tool.package);
        assert!(
            depends.contains(package)
                || (!needed && (recommends.contains(package) || base.contains(&package))),
            "{tool:?}"
        );
    }
    let setups_own = ["sudo", "sudo-rs", "systemd", "passwd"];
    for package in depends.union(&recommends) {
        assert!(
            TOOLS.iter().any(|tool| tool.package == *package) || setups_own.contains(package),
            "no tool of the table is in {package}"
        );
    }
}

/// Ledger row 32: each tool Layout 3's tests need comes with the package.
#[test]
fn every_tool_of_layout_3_is_a_dependency() {
    let control = std::fs::read_to_string(repo().join("packaging/debian/control.in")).unwrap();
    let packages: BTreeSet<String> = control
        .lines()
        .filter_map(|l| {
            l.strip_prefix("Depends: ")
                .or_else(|| l.strip_prefix("Recommends: "))
        })
        .flat_map(|l| l.split([',', '|']))
        .map(|p| p.trim().to_string())
        .collect();
    let source = std::fs::read_to_string(repo().join("tests/test_dependencies.rs")).unwrap();
    let table = source
        .split("const LAYOUT3_TOOLS")
        .nth(1)
        .and_then(|t| t.split("];").next())
        .expect("the table");
    let needed: Vec<&str> = table
        .lines()
        .filter(|l| l.trim_start().starts_with("(\""))
        .map(|l| l.split('"').nth(5).unwrap())
        .collect();
    assert!(needed.len() >= 8, "the control: {needed:?}");
    for n in needed {
        assert!(packages.contains(n), "{n} is in neither: {packages:?}");
    }
}

#[test]
fn the_tarball_holds_the_same_tree_and_the_two_installers() {
    let Some(b) = built() else { return };
    let list = listing(&run("tar", &["--numeric-owner", "-tvzf", &b.out(TAR)]));
    let names: Vec<_> = list.iter().map(|l| l.2.clone()).collect();
    let mut sorted = names.clone();
    // tar sorts by name within a folder, where a folder is its name alone.
    sorted.sort_by_key(|n| n.trim_end_matches('/').replace('/', "\0"));
    assert_eq!(names, sorted);
    for (_, owner, path) in &list {
        assert_eq!(owner, "0/0", "{path}");
        assert!(path.starts_with(&format!("{TOP}/")), "{path}");
    }
    let (tree, rest): (BTreeSet<_>, BTreeSet<_>) = files_of(&list)
        .into_iter()
        .map(|(p, x)| (p.strip_prefix(&format!("{TOP}/")).unwrap().to_string(), x))
        .partition(|(p, _)| p.starts_with("root/"));
    let tree: BTreeSet<_> = tree
        .into_iter()
        .map(|(p, x)| (p["root/".len()..].to_string(), x))
        .collect();
    assert_eq!(tree, expected());
    assert_eq!(
        rest,
        [
            ("VERSION", false),
            ("install.sh", true),
            ("uninstall.sh", true),
            ("maintainer/postinst", true),
            ("maintainer/postrm", true),
            ("maintainer/preinst", true),
            ("maintainer/prerm", true),
        ]
        .map(|(p, x)| (p.to_string(), x))
        .into()
    );
    for (f, _) in &tree {
        assert_eq!(
            std::fs::read(b.deb_tree().join(f)).unwrap(),
            std::fs::read(b.tar_tree().join("root").join(f)).unwrap(),
            "{f}"
        );
    }
}

#[test]
fn it_prints_each_sha256_and_the_same_inputs_give_the_same_bytes() {
    let Some(b) = built() else { return };
    let sums: Vec<String> = [DEB, TAR]
        .iter()
        .map(|n| format!("{}  {n}", sha256_of_file(Path::new(&b.out(n))).unwrap()))
        .collect();
    assert_eq!(b.stdout.lines().collect::<Vec<_>>(), sums);
    let again = b.inputs.build(V);
    assert!(again.status.success());
    assert_eq!(text(&again.stdout), b.stdout);
    // Every file's time is the epoch's.
    for list in [
        run("dpkg-deb", &["-c", &b.out(DEB)]),
        run("tar", &["-tvzf", &b.out(TAR)]),
    ] {
        assert!(list.lines().count() > 100);
        assert!(list.lines().all(|l| l.contains(" 2023-11-1")), "{list}");
    }
}

#[test]
fn a_program_or_a_tree_of_another_release_is_refused() {
    if built().is_none() {
        return;
    }
    let refused = |version_line: &str, version: &str, why: &str| {
        let i = Inputs::new(version_line);
        let o = i.build(version);
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        assert!(text(&o.stderr).contains(why), "{why}: {o:?}");
        assert!(!i.at("out").exists(), "nothing was made");
    };
    refused("tapectl 2.5.1 (x)", V, "not tapectl 2.5.0");
    refused("tapectl 2.5.0-dirty (x)", V, "not tapectl 2.5.0");
    refused("tapectl 9.9.9 (x)", "9.9.9", "docs/releases/9.9.9.md");
    refused("tapectl 2.5 (x)", "2.5", "is not X.Y.Z");
}

/// Ledger row 31: the age carried is the pinned one or there is no package.
#[test]
fn an_age_that_is_not_the_pin_is_refused_however_it_came() {
    if built().is_none() {
        return;
    }
    let i = Inputs::new("tapectl 2.5.0 (x)");
    std::fs::write(i.at("age-dir/age-keygen"), "another\n").unwrap();
    let o = i.build(V);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(text(&o.stderr).contains("not the pin"), "{o:?}");
    assert!(text(&o.stderr).contains("keygen_sha256"), "{o:?}");
    std::fs::remove_file(i.at("age-dir/age-keygen")).unwrap();
    assert!(text(&i.build(V).stderr).contains("has no age-keygen"));

    // Without the seam the pins are the program's own.
    let i = Inputs::new("tapectl 2.5.0 (x)");
    let o = i
        .command(V)
        .arg("--age-dir")
        .arg(i.at("age-dir"))
        .env_remove("TAPECTL_BUILD_AGE_PINS")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains(HEIR_AGE.age_sha256), "{o:?}");

    // Downloaded: the tarball is held to its pin before it is unpacked.
    std::fs::create_dir_all(i.at("made/age")).unwrap();
    for f in ["age", "age-keygen"] {
        std::fs::copy(i.at("age-dir").join(f), i.at("made/age").join(f)).unwrap();
    }
    let (made, tarball) = (i.at("made"), i.at("age.tar.gz"));
    run(
        "tar",
        &[
            "-czf",
            tarball.to_str().unwrap(),
            "-C",
            made.to_str().unwrap(),
            "age",
        ],
    );
    std::fs::create_dir(i.at("bin")).unwrap();
    stub::executable(
        &i.at("bin/curl"),
        &format!(
            "#!/bin/sh\necho \"$*\" >>'{0}/curl.calls'\nexec cp '{0}/age.tar.gz' \"$3\"\n",
            i.dir.path().display()
        ),
    );
    let download = || {
        i.command(V)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    i.at("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .output()
            .unwrap()
    };
    let sha = |f: &str| sha256_of_file(&i.at(f)).unwrap();
    let (age, keygen) = (sha("age-dir/age"), sha("age-dir/age-keygen"));
    i.pins(&age, &keygen, &"0".repeat(64));
    let o = download();
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(text(&o.stderr).contains("tarball_sha256"), "{o:?}");
    i.pins(&age, &keygen, &sha("age.tar.gz"));
    let o = download();
    assert!(o.status.success(), "{o:?}");
    let calls = std::fs::read_to_string(i.at("curl.calls")).unwrap();
    assert!(calls.contains("https://example.invalid/age.tar.gz"));
}

/// The suite and every script it finds by its own folder are in the package,
/// and it starts where there is no checkout.
#[test]
fn the_rehearsal_suite_stands_alone() {
    let Some(b) = built() else { return };
    let dir = b.deb_tree().join("usr/lib/tapectl/rehearsal");
    // The list the suite's own header states is the folder, no more and no less.
    let stated = suite_files::stated();
    let packed: BTreeSet<String> = expected()
        .into_iter()
        .filter_map(|(f, _)| Some(f.strip_prefix("usr/lib/tapectl/rehearsal/")?.to_owned()))
        .collect();
    assert_eq!(packed, stated);
    let mut found = 0;
    for f in &stated {
        let source = std::fs::read_to_string(dir.join(f)).unwrap();
        for l in source.lines().filter(|l| !l.trim_start().starts_with('#')) {
            for start in ["$(dirname \"$0\")/", "$(dirname \"${BASH_SOURCE[0]}\")/"] {
                if let Some((_, rest)) = l.split_once(start) {
                    let name: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || "./-_".contains(*c))
                        .collect();
                    assert!(dir.join(&name).is_file(), "{f} wants {name}");
                    found += 1;
                }
            }
        }
    }
    assert!(found >= 2, "the control: {found}");
    let o = Command::new("bash")
        .arg(dir.join("lifecycle-suite.sh"))
        .arg("--list")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    assert!(text(&o.stdout).contains("first-year"), "{o:?}");
}

/// What bash completes after `words` with `script` loaded.
fn complete(script: &Path, words: &[&str]) -> Vec<String> {
    let o = Command::new("bash")
        .arg("-c")
        .arg(
            r#"source "$1"; shift
COMP_WORDS=("$@"); COMP_CWORD=$(( $# - 1 ))
f="$(complete -p "$1" | sed -n 's/.*-F \([^ ]*\) .*/\1/p')"
"$f" "$1" "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD-1]}"
printf '%s\n' "${COMPREPLY[@]}""#,
        )
        .arg("complete")
        .arg(script)
        .args(words)
        .output()
        .unwrap();
    text(&o.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Ledger row 47: one function completes both commands, and a removed
/// spelling is never offered; the man pages are the repository's.
#[test]
fn completion_serves_both_commands_and_the_man_pages_unpack() {
    let Some(b) = built() else { return };
    let share = b.deb_tree().join("usr/share");
    for program in ["tapectl", "tapectl-op"] {
        let script = share.join("bash-completion/completions").join(program);
        assert_eq!(complete(&script, &[program, "drive", "a"]), ["add"]);
        let ba = complete(&script, &[program, "ba"]);
        assert!(!ba.iter().any(|c| c == "backend"), "{ba:?}");
    }
    let page = share.join("man/man1/tapectl-status.1.gz");
    assert_eq!(
        run("gzip", &["-dc", page.to_str().unwrap()]),
        std::fs::read_to_string(repo().join("docs/man/tapectl-status.1")).unwrap()
    );
}

/// Ledger row 48.
#[test]
fn the_tmpfiles_file_holds_one_rule() {
    let Some(b) = built() else { return };
    let rules =
        std::fs::read_to_string(b.deb_tree().join("usr/lib/tmpfiles.d/tapectl.conf")).unwrap();
    let rules: Vec<_> = rules
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(rules, ["d /run/tapectl 0700 tapectl tapectl -"]);
}

// ---- the tarball's installer ----

/// An unpacked tarball of its own, a root to install into, and stubs for the
/// tools that act on a host. Each maintainer script notes how it was called.
struct Staged {
    dir: TempDir,
}

impl Staged {
    fn new(b: &Built) -> Staged {
        let s = Staged {
            dir: TempDir::new().unwrap(),
        };
        for d in ["root", "bin"] {
            std::fs::create_dir(s.at(d)).unwrap();
        }
        run(
            "cp",
            &[
                "-R",
                b.tar_tree().to_str().unwrap(),
                s.at("new").to_str().unwrap(),
            ],
        );
        for script in ["preinst", "postinst", "prerm", "postrm"] {
            let p = s.at("new/maintainer").join(script);
            let real = s.at("new/maintainer").join(format!("{script}.real"));
            std::fs::rename(&p, &real).unwrap();
            stub::executable(
                &p,
                &format!(
                    "#!/bin/sh\necho \"{script} $*\" >>'{}'\nexec '{}' \"$@\"\n",
                    s.at("calls").display(),
                    real.display()
                ),
            );
        }
        for (tool, body) in [
            ("getent", "exit 2"),
            ("groupadd", ""),
            ("useradd", ""),
            ("usermod", ""),
            ("chown", ""),
            ("systemd-tmpfiles", ""),
            ("dpkg-query", ""),
        ] {
            stub::executable(&s.at("bin").join(tool), &format!("#!/bin/sh\n{body}\n"));
        }
        s
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn run(&self, script: &str, args: &[&str]) -> Output {
        Command::new("/bin/sh")
            .arg(self.at("new").join(script))
            .args(args)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.at("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .current_dir(self.dir.path())
            .output()
            .unwrap()
    }

    fn staged(&self, script: &str, more: &[&str]) -> Output {
        self.run(script, &[&["--root", "root"], more].concat())
    }

    fn calls(&self) -> Vec<String> {
        let f = self.at("calls");
        let c = std::fs::read_to_string(&f).unwrap_or_default();
        let _ = std::fs::remove_file(f);
        c.lines().map(str::to_owned).collect()
    }

    /// A file of the host's own, whatever this process's umask.
    fn put(&self, rel: &str, text: &str) {
        std::fs::write(self.at(rel), text).unwrap();
        std::fs::set_permissions(self.at(rel), std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn version(&self, v: &str) {
        // The build refuses a program that says another version than the tree.
        let program = self.at("new/root/usr/bin/tapectl");
        let old = std::fs::read_to_string(self.at("new/VERSION")).unwrap();
        let text = std::fs::read_to_string(&program).unwrap();
        let (is, was) = (format!("tapectl {v} "), format!("tapectl {} ", old.trim()));
        assert!(text.contains(&was), "{text}");
        std::fs::write(&program, text.replace(&was, &is)).unwrap();
        std::fs::write(self.at("new/VERSION"), format!("{v}\n")).unwrap();
    }

    fn installed(&self) -> BTreeSet<(String, bool)> {
        let root = self.at("root");
        run(
            "find",
            &[root.to_str().unwrap(), "-type", "f", "-printf", "%P\n"],
        )
        .lines()
        .map(|p| {
            let m = std::fs::metadata(root.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert!(m == 0o755 || m == 0o644, "{p}: {m:o}");
            (p.to_string(), m == 0o755)
        })
        .collect()
    }
}

#[test]
fn the_tarball_installs_upgrades_and_uninstalls_as_dpkg_would() {
    let Some(b) = built() else { return };
    let s = Staged::new(b);
    // Unpacked under another umask: the modes installed are the package's.
    run(
        "chmod",
        &["-R", "g+w,o-r", s.at("new/root").to_str().unwrap()],
    );
    let o = s.staged("install.sh", &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(text(&o.stdout), "next: tapectl setup --system\n");
    assert_eq!(s.calls(), ["preinst install", "postinst configure "]);
    let record = "usr/lib/tapectl/INSTALLED-FILES";
    let mut want = expected();
    for f in ["usr/lib/tapectl/VERSION", record] {
        want.insert((f.to_string(), false));
    }
    assert_eq!(s.installed(), want);
    let version = || std::fs::read_to_string(s.at("root/usr/lib/tapectl/VERSION")).unwrap();
    assert_eq!(version(), "2.5.0\n");
    assert!(s.at("root/var/lib/tapectl").is_dir());

    // A newer one that lacks a file.
    s.version("2.5.1");
    std::fs::remove_file(s.at("new/root/usr/share/doc/tapectl/configuration.md")).unwrap();
    std::fs::write(s.at("new/root/usr/bin/tapectl-op"), "newer\n").unwrap();
    s.put("root/usr/lib/tapectl/mine", "not the package's\n");
    let o = s.staged("install.sh", &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(
        text(&o.stdout),
        "upgrade not finished: run tapectl setup --system\n"
    );
    assert_eq!(
        s.calls(),
        [
            "prerm upgrade 2.5.1",
            "preinst upgrade 2.5.0 2.5.1",
            "postinst configure 2.5.0"
        ]
    );
    assert_eq!(version(), "2.5.1\n");
    assert!(!s.at("root/usr/share/doc/tapectl/configuration.md").exists());
    assert_eq!(
        std::fs::read_to_string(s.at("root/usr/bin/tapectl-op")).unwrap(),
        "newer\n"
    );
    assert!(s.at("root/etc/tapectl/upgrade-pending").is_file());

    // A refusal, unwound in dpkg's order with nothing copied.
    let before = s.installed();
    s.version("2.5.0");
    std::fs::write(s.at("new/root/usr/bin/tapectl-op"), "older\n").unwrap();
    let o = s.staged("install.sh", &[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(text(&o.stderr).contains("2.5.0 is older than the installed 2.5.1"));
    assert!(text(&o.stderr).contains("nothing was installed"));
    assert_eq!(
        s.calls(),
        [
            "prerm upgrade 2.5.0",
            "preinst upgrade 2.5.1 2.5.0",
            "postrm abort-upgrade 2.5.1 2.5.0",
            "postinst abort-upgrade 2.5.0"
        ]
    );
    assert_eq!(s.installed(), before);
    assert_eq!(version(), "2.5.1\n");

    // The record is only ever a list of files below usr/.
    let mut lines = std::fs::read_to_string(s.at("root").join(record)).unwrap();
    s.put("root/outside", "keep");
    lines.push_str("outside\nusr/../outside\n/usr/x\n\n");
    std::fs::write(s.at("root").join(record), lines).unwrap();
    s.put("root/var/lib/tapectl/tapectl.db", "the catalog");
    let o = s.staged("uninstall.sh", &["--purge"]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(s.calls(), ["prerm remove", "postrm remove", "postrm purge"]);
    assert!(text(&o.stdout).contains("THE ONLY PRIVATE KEYS"));
    let left: Vec<_> = s.installed().into_iter().map(|f| f.0).collect();
    assert_eq!(
        left,
        [
            "etc/tapectl/upgrade-pending",
            "outside",
            "usr/lib/tapectl/mine",
            "var/lib/tapectl/tapectl.db"
        ]
    );
    let o = s.staged("uninstall.sh", &[]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("no install.sh has installed"));
}

#[test]
fn a_file_that_cannot_be_copied_leaves_the_host_as_it_was() {
    let Some(b) = built() else { return };
    let s = Staged::new(b);
    assert!(s.staged("install.sh", &[]).status.success());
    let before = s.installed();
    s.calls();
    s.version("2.5.1");
    stub::executable(
        &s.at("bin/cp"),
        "#!/bin/sh\ncase $2 in */tapectl-status.1.gz.*) echo 'cp: disk full' >&2; exit 1 ;; esac\n\
         PATH=${PATH#*:}; exec cp \"$@\"\n",
    );
    let o = s.staged("install.sh", &[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(text(&o.stderr).contains("disk full"));
    assert_eq!(s.installed(), before, "no half copy, and no mark");
    assert_eq!(
        s.calls()[2..],
        [
            "postrm abort-upgrade 2.5.0 2.5.1",
            "postinst abort-upgrade 2.5.1"
        ]
    );
}

/// Without `--root` only root installs, and never beside dpkg's own copy. An
/// `id` that says root lets the second be asked; it stops before any change.
#[test]
fn a_real_install_wants_root_and_no_dpkg_package() {
    let Some(b) = built() else { return };
    let s = Staged::new(b);
    for script in ["install.sh", "uninstall.sh"] {
        stub::executable(&s.at("bin/id"), "#!/bin/sh\necho 1000\n");
        let o = s.run(script, &[]);
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        assert!(text(&o.stderr).contains("run it as root"), "{o:?}");
        let o = s.run(script, &["--root", "/"]);
        assert_eq!(o.status.code(), Some(1), "{o:?}");
    }
    stub::executable(&s.at("bin/id"), "#!/bin/sh\necho 0\n");
    stub::executable(&s.at("bin/dpkg-query"), "#!/bin/sh\nprintf installed\n");
    let o = s.run("install.sh", &[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(text(&o.stderr).contains("with the .deb"), "{o:?}");
    assert!(s.calls().is_empty());
}

/// uninstall.sh takes off what install.sh put on, and never the settings of an
/// install that is somebody else's. The maintainer scripts are stand-ins here:
/// without `--root` the real ones would act on this host.
#[test]
fn an_uninstall_leaves_an_install_it_did_not_make() {
    let Some(b) = built() else { return };
    let s = Staged::new(b);
    for script in ["preinst", "postinst", "prerm", "postrm"] {
        stub::executable(
            &s.at("new/maintainer").join(script),
            &format!(
                "#!/bin/sh\necho \"{script} $*\" >>'{}'\n",
                s.at("calls").display()
            ),
        );
    }
    stub::executable(&s.at("bin/id"), "#!/bin/sh\necho 0\n");
    stub::executable(&s.at("bin/dpkg-query"), "#!/bin/sh\nprintf installed\n");
    for args in [&["--purge"][..], &[]] {
        let o = s.run("uninstall.sh", args);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {o:?}");
        assert!(text(&o.stderr).contains("apt purge tapectl"), "{o:?}");
        assert!(s.calls().is_empty(), "{args:?}");
    }

    // Below a root dpkg is not asked: a program with no record says enough.
    std::fs::create_dir_all(s.at("root/usr/bin")).unwrap();
    s.put("root/usr/bin/tapectl", "somebody's");
    let o = s.staged("uninstall.sh", &["--purge"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(text(&o.stderr).contains("usr/bin/tapectl"), "{o:?}");
    assert!(s.calls().is_empty());

    // The purge after an earlier uninstall: no program, no record.
    std::fs::remove_file(s.at("root/usr/bin/tapectl")).unwrap();
    let o = s.staged("uninstall.sh", &["--purge"]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(s.calls(), ["postrm purge"]);
}

#[test]
fn lint_the_build_and_the_installers() {
    for (f, shell) in [
        ("packaging/build.sh", "bash"),
        ("packaging/tarball/install.sh", "sh"),
        ("packaging/tarball/uninstall.sh", "sh"),
    ] {
        let p = repo().join(f);
        assert_ne!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o111,
            0,
            "{f}"
        );
        run(shell, &["-n", p.to_str().unwrap()]);
        if on_path("shellcheck") {
            let o = Command::new("shellcheck").arg(&p).output().unwrap();
            assert!(o.status.success(), "{}", text(&o.stdout));
        } else {
            eprintln!("SKIPPED: `shellcheck` is not installed on this host");
        }
    }
}

/// Whether `text` holds a version of the form N.N.N.
fn names_a_release(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .any(|word| {
            let parts: Vec<&str> = word.trim_matches('.').split('.').collect();
            parts.len() == 3 && parts.iter().all(|p| !p.is_empty())
        })
}

/// Which release a host installs is `docs/handoff.md`'s alone, and which key is
/// its escrow is the command line's: a host's answers file, which the package
/// carries, holds neither.
#[test]
fn a_hosts_answers_file_names_no_release_and_no_key() {
    let handoff = std::fs::read_to_string(repo().join("docs/handoff.md")).unwrap();
    assert!(names_a_release(&handoff), "the control: docs/handoff.md");
    let mut files = 0;
    for entry in std::fs::read_dir(repo().join("contrib/hosts")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (number, line) in text.lines().enumerate() {
            let at = format!("{}:{}: {line}", path.display(), number + 1);
            assert!(!names_a_release(line), "a release: {at}");
            let upper = line.to_ascii_uppercase();
            assert!(!upper.contains("AGE1"), "an age key: {at}");
            assert!(!upper.contains("AGE-SECRET-KEY"), "a secret key: {at}");
        }
        files += 1;
    }
    assert!(files >= 2, "{files} answers files");
}
