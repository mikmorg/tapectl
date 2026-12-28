//! Issue #617: a script that asks whether ANOTHER user may read, write or
//! execute a path must ask bash's builtin `test`, run as that user, never the
//! external `/usr/bin/test` (or `[`) through `sudo -u`. On Ubuntu 26.04 that
//! binary is uutils, whose `-r`, `-w` and `-x` ignore supplementary groups and
//! ACLs: the old installer refused the tape group's drive for the service
//! user, and every ACL grant it made read back as refused.
//!
//! The harnesses spell the bash form out. `tapectl setup --system` asks no
//! `test` at all: the service user's own process answers (`setup-service
//! probe-dir` and `probe-device`, `src/setup/system/service.rs`). This holds
//! both shapes in the source; the behaviour under uutils was measured in the
//! u26 container (#617).

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every file under `dir`, to any depth.
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let p = e.unwrap().path();
        if p.is_dir() {
            files_under(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// The shell files that may run a command as another user: by their name, or
/// by their first line (the maintainer scripts and `tapectl-op` have no
/// extension).
fn shell_files() -> Vec<PathBuf> {
    let mut all = Vec::new();
    for dir in ["scripts", "packaging"] {
        files_under(&repo().join(dir), &mut all);
    }
    let mut out: Vec<PathBuf> = all
        .into_iter()
        .filter(|p| {
            let text = String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned();
            let first = text.lines().next().unwrap_or("");
            p.extension().is_some_and(|e| e == "sh")
                || (first.starts_with("#!") && first.trim_end().ends_with("sh"))
        })
        .collect();
    out.sort();
    out
}

/// A line that runs the external `test` or `[` as another user: `as_svc test`,
/// `as_svc [`, or `sudo -u USER [-H] test|[|/usr/bin/test …`, outside a comment.
fn asks_the_external_test(line: &str) -> bool {
    let code = line.trim_start();
    if code.starts_with('#') {
        return false;
    }
    let words: Vec<&str> = code.split_whitespace().collect();
    let is_test = |w: &str| matches!(w, "test" | "[" | "/usr/bin/test" | "/usr/bin/[");
    words.windows(2).any(|w| w[0] == "as_svc" && is_test(w[1]))
        || words
            .windows(4)
            .any(|w| w[0] == "sudo" && w[1] == "-u" && is_test(w[3]))
        || words
            .windows(5)
            .any(|w| w[0] == "sudo" && w[1] == "-u" && w[3] == "-H" && is_test(w[4]))
}

fn offenders(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .enumerate()
        .filter(|(_, l)| asks_the_external_test(l))
        .map(|(i, l)| format!("{}:{}: {}", path.display(), i + 1, l.trim()))
        .collect()
}

#[test]
fn the_matcher_finds_each_shape_it_forbids() {
    // The positive control: a check that only asserts absence cannot tell
    // "found nothing" from "searched nothing".
    for bad in [
        r#"  as_svc test -r "$NST" && as_svc test -w "$NST" || die "x""#,
        r#"as_svc [ -x "$p" ] || setfacl -m "u:$SVC_USER:x" "$p""#,
        r#"sudo -u "$SVC_USER" -H test -x "$TAPECTL" || die "x""#,
        r#"sudo -u tapectl /usr/bin/test -r /dev/nst0"#,
    ] {
        assert!(asks_the_external_test(bad), "missed: {bad}");
    }
    for good in [
        r#"svc_test -r "$NST" && svc_test -w "$NST" || die "x""#,
        r#"sudo -u "$SVC_USER" -H /bin/bash -c 'test -x "$1"' _ "$TAPECTL""#,
        r#"# Never `as_svc test`: through sudo that runs /usr/bin/test"#,
        r#"[ -r "$f" ] && test -w "$f""#,
    ] {
        assert!(!asks_the_external_test(good), "flagged: {good}");
    }
}

#[test]
fn no_script_asks_the_external_test_as_another_user() {
    let files = shell_files();
    for reached in [
        "scripts/lifecycle-suite.sh",
        "scripts/lib/tape-lock.sh",
        "packaging/debian/preinst",
        "packaging/tarball/install.sh",
        "packaging/tree/usr/bin/tapectl-op",
    ] {
        assert!(
            files.iter().any(|p| p.ends_with(reached)),
            "the scan did not reach {reached}: {files:?}"
        );
    }
    let found: Vec<String> = files.iter().flat_map(|p| offenders(p)).collect();
    assert!(
        found.is_empty(),
        "these run /usr/bin/test as another user; use \
         `sudo -u USER -H /bin/bash -c 'test …'` (#617):\n{}",
        found.join("\n")
    );
}

/// Whether a line of Rust names the external `test`: as a word of a command,
/// or inside a command line.
fn names_the_external_test(line: &str) -> bool {
    let code = line.trim_start();
    if code.starts_with("//") {
        return false;
    }
    let as_a_word = ["\"test\", \"-", "\"[\", \"-", "/usr/bin/test", "/usr/bin/["];
    let in_a_line = [
        "test -r ", "test -w ", "test -x ", "[ -r ", "[ -w ", "[ -x ",
    ];
    as_a_word.iter().chain(&in_a_line).any(|w| code.contains(w))
}

/// The guided setup and the rehearsal, which act as the service user, never
/// run the external `test`: the service user's own process answers.
#[test]
fn the_setup_and_the_rehearsal_run_no_external_test() {
    for bad in [
        r#"host.service(&["test", "-r", path])"#,
        r#"format!("sudo -u tapectl test -w {dir}")"#,
        r#"argv.push("/usr/bin/[".into());"#,
    ] {
        assert!(names_the_external_test(bad), "missed: {bad}");
    }
    assert!(!names_the_external_test(
        "// `sudo -u tapectl test -r` lies"
    ));
    let mut files = vec![repo().join("src/rehearse.rs")];
    files_under(&repo().join("src/setup"), &mut files);
    files_under(&repo().join("src/rehearse"), &mut files);
    let service = repo().join("src/setup/system/service.rs");
    assert!(files.contains(&service), "{files:?}");
    let text = std::fs::read_to_string(&service).unwrap();
    for asks in ["probe-dir", "probe-device", "access(node"] {
        assert!(text.contains(asks), "service.rs: {asks}");
    }
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        for (i, l) in text.lines().enumerate() {
            assert!(
                !names_the_external_test(l),
                "{}:{}: {}",
                f.display(),
                i + 1,
                l.trim()
            );
        }
    }
}
